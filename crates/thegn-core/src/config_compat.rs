//! Bounded compatibility for the project/program vocabulary transition.
//!
//! TOML aliases are normalized before serde sees the document.  Doing this at
//! the raw-document boundary lets us diagnose duplicate canonical/legacy keys
//! while keeping the internal `Workspace*` names stable.

use serde::Serialize;
use std::collections::BTreeMap;

/// Legacy spellings remain accepted for three stable releases.
pub const LEGACY_RELEASE_WINDOW: u8 = 3;
/// Named removal policy shown to users alongside the compatibility window.
pub const LEGACY_REMOVAL_RELEASE: &str = "the fourth stable release after introduction";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedToml {
    pub body: String,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NormalizeError {
    Parse(String),
    Budget(crate::config_budget::BudgetError),
    Serialize(String),
}

impl std::fmt::Display for NormalizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(error) => f.write_str(error),
            Self::Budget(error) => write!(f, "{error}"),
            Self::Serialize(error) => f.write_str(error),
        }
    }
}

impl std::error::Error for NormalizeError {}

/// Normalize legacy project/workspace config spellings and report every
/// compatibility use.  Canonical values/tables always win on duplicates.
pub fn normalize(body: &str) -> Result<NormalizedToml, String> {
    normalize_admission(body).map_err(|error| error.to_string())
}

pub fn normalize_admission(body: &str) -> Result<NormalizedToml, NormalizeError> {
    crate::config_budget::scan(body.as_bytes()).map_err(NormalizeError::Budget)?;
    // Never format the decoder's own error: its `Display` echoes the source
    // line, which would disclose the value after an unterminated quote.
    let mut value: toml::Value = toml::from_str(body).map_err(|error| {
        NormalizeError::Parse(crate::config_validate::syntax_diagnostic(body, &error))
    })?;
    crate::config_budget::check_toml_value(&value).map_err(NormalizeError::Budget)?;
    let mut diagnostics = Vec::new();
    let root = value
        .as_table_mut()
        .ok_or_else(|| NormalizeError::Parse("config document must be a TOML table".to_string()))?;

    rename_scalar(
        root,
        "projects_dir",
        "workspaces_dir",
        None,
        &mut diagnostics,
    );

    if let Some(ui) = root.get_mut("ui").and_then(toml::Value::as_table_mut) {
        rename_scalar(
            ui,
            "confirm_delete_project",
            "confirm_delete_workspace",
            Some("ui"),
            &mut diagnostics,
        );
        rename_scalar(
            ui,
            "sidebar_project_sort",
            "sidebar_workspace_sort",
            Some("ui"),
            &mut diagnostics,
        );
    }

    normalize_project_tables(root, &mut diagnostics);
    strip_removed_workflow_tables(root, &mut diagnostics);
    strip_calendar_read_only(root, &mut diagnostics);

    // Preflight the encoded size arithmetic before TOML's serializer allocates.
    // Header paths repeat for every descendant table, so account for the full
    // inherited path at each node rather than a fixed depth multiplier.
    let _encoded_bound = encoded_upper_bound(&value).map_err(NormalizeError::Budget)?;
    let mut buffer = toml::ser::Buffer::new();
    value
        .serialize(toml::ser::Serializer::new(&mut buffer))
        .map_err(|error| NormalizeError::Serialize(format!("cannot normalize config: {error}")))?;
    let body = buffer.to_string();
    if body.len() > crate::config_budget::MAX_NORMALIZED_BYTES {
        return Err(NormalizeError::Budget(
            crate::config_budget::BudgetError::AggregateBytes,
        ));
    }
    Ok(NormalizedToml { body, diagnostics })
}

/// Convert a dotted key used by `config get/set` or `--set` to its canonical
/// spelling.  Legacy keys are still accepted by callers during the window.
pub fn canonical_key(key: &str) -> String {
    match key {
        "workspaces_dir" => "projects_dir".to_string(),
        "ui.confirm_delete_workspace" => "ui.confirm_delete_project".to_string(),
        "ui.sidebar_workspace_sort" => "ui.sidebar_project_sort".to_string(),
        _ if key == "workspace" || key.starts_with("workspace.") => {
            format!("project{}", &key[9..])
        }
        _ => key.to_string(),
    }
}

fn rename_scalar(
    table: &mut toml::map::Map<String, toml::Value>,
    canonical: &str,
    legacy: &str,
    section: Option<&str>,
    diagnostics: &mut Vec<String>,
) {
    let legacy_path = section.map_or_else(|| legacy.to_string(), |s| format!("{s}.{legacy}"));
    let canonical_path =
        section.map_or_else(|| canonical.to_string(), |s| format!("{s}.{canonical}"));
    if table.contains_key(legacy) {
        if table.contains_key(canonical) {
            table.remove(legacy);
            push_diagnostic(
                diagnostics,
                format_args!(
                    "duplicate config keys `{canonical_path}` and `{legacy_path}`; using canonical `{canonical_path}` (legacy accepted for {LEGACY_RELEASE_WINDOW} stable releases; removal: {LEGACY_REMOVAL_RELEASE})"
                ),
            );
        } else if let Some(value) = table.remove(legacy) {
            table.insert(canonical.to_string(), value);
            push_diagnostic(
                diagnostics,
                format_args!(
                    "deprecated config key `{legacy_path}`; use `{canonical_path}` (accepted for {LEGACY_RELEASE_WINDOW} stable releases; removal: {LEGACY_REMOVAL_RELEASE})"
                ),
            );
        }
    }
}

fn normalize_project_tables(
    root: &mut toml::map::Map<String, toml::Value>,
    diagnostics: &mut Vec<String>,
) {
    // Own the legacy table: its values move into `project` below, so a
    // config that still spells every project `workspace.*` is not deep-copied
    // on each load.
    let legacy_table = match root.remove("workspace") {
        None => return,
        Some(toml::Value::Table(table)) => table,
        Some(other) => {
            // Leave malformed legacy values visible to strict validation
            // rather than changing the error into a compatibility diagnostic.
            root.insert("workspace".to_string(), other);
            return;
        }
    };

    if root.get("project").is_some_and(|value| !value.is_table()) {
        root.insert("workspace".to_string(), toml::Value::Table(legacy_table));
        return;
    }
    let Some(canonical_table) = root
        .entry("project")
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
    else {
        return;
    };

    // BTreeMap makes diagnostics deterministic while retaining TOML values.
    let entries: BTreeMap<_, _> = legacy_table.into_iter().collect();
    if entries.is_empty() {
        push_diagnostic(
            diagnostics,
            format_args!(
                "deprecated config table `workspace`; use `project` (accepted for {LEGACY_RELEASE_WINDOW} stable releases; removal: {LEGACY_REMOVAL_RELEASE})"
            ),
        );
    }
    for (slug, item) in entries {
        if canonical_table.contains_key(&slug) {
            push_diagnostic(
                diagnostics,
                format_args!(
                    "duplicate config tables `project.{slug}` and `workspace.{slug}`; using canonical `project.{slug}` (legacy accepted for {LEGACY_RELEASE_WINDOW} stable releases; removal: {LEGACY_REMOVAL_RELEASE})"
                ),
            );
        } else {
            push_diagnostic(
                diagnostics,
                format_args!(
                    "deprecated config table `workspace.{slug}`; use `project.{slug}` (accepted for {LEGACY_RELEASE_WINDOW} stable releases; removal: {LEGACY_REMOVAL_RELEASE})"
                ),
            );
            canonical_table.insert(slug, item);
        }
    }
}

/// Top-level tables of the removed declarative workflow config. Nothing ever
/// ran them; `[[pipeline.stages]]` is the Lead's chart.
const REMOVED_WORKFLOW_ROOTS: [&str; 2] = ["workflow", "workflows"];

/// Drop `[workflow]` / `[workflows.*]` from an older config so it still loads,
/// reporting the removal once per document however many charts it held.
fn strip_removed_workflow_tables(
    root: &mut toml::map::Map<String, toml::Value>,
    diagnostics: &mut Vec<String>,
) {
    let mut first = None;
    for key in REMOVED_WORKFLOW_ROOTS {
        if root.remove(key).is_some() {
            first.get_or_insert(key);
        }
    }
    if let Some(key) = first {
        push_diagnostic(
            diagnostics,
            format_args!(
                "deprecated config key `{key}`; `[workflow]` and `[workflows.*]` were removed and are ignored, so delete them (configure `[[pipeline.stages]]` for the Lead's chart)"
            ),
        );
    }
}

/// Drop `read_only` from `[[calendar.accounts]]`: every source is read-only, so
/// the key has nothing to control. One warning per account that still sets it.
fn strip_calendar_read_only(
    root: &mut toml::map::Map<String, toml::Value>,
    diagnostics: &mut Vec<String>,
) {
    let Some(accounts) = root
        .get_mut("calendar")
        .and_then(|calendar| calendar.get_mut("accounts"))
        .and_then(toml::Value::as_array_mut)
    else {
        return;
    };
    for (index, account) in accounts.iter_mut().enumerate() {
        if let Some(table) = account.as_table_mut()
            && table.remove("read_only").is_some()
        {
            push_diagnostic(
                diagnostics,
                format_args!(
                    "deprecated config key `calendar.accounts[{index}].read_only`; it is ignored because calendar sources are always read-only, so delete it"
                ),
            );
        }
    }
}

fn encoded_upper_bound(value: &toml::Value) -> Result<usize, crate::config_budget::BudgetError> {
    fn add(total: &mut usize, amount: usize) -> Result<(), crate::config_budget::BudgetError> {
        *total = total
            .checked_add(amount)
            .filter(|value| *value <= crate::config_budget::MAX_NORMALIZED_BYTES)
            .ok_or(crate::config_budget::BudgetError::AggregateBytes)?;
        Ok(())
    }

    fn string_bytes(value: &str) -> Result<usize, crate::config_budget::BudgetError> {
        value
            .len()
            .checked_mul(6)
            .and_then(|value| value.checked_add(2))
            .filter(|value| *value <= crate::config_budget::MAX_NORMALIZED_BYTES)
            .ok_or(crate::config_budget::BudgetError::AggregateBytes)
    }

    fn walk(
        value: &toml::Value,
        path_bytes: usize,
    ) -> Result<usize, crate::config_budget::BudgetError> {
        let mut total = 0;
        match value {
            toml::Value::String(value) => add(&mut total, string_bytes(value)?.saturating_add(8))?,
            toml::Value::Integer(_) | toml::Value::Float(_) | toml::Value::Datetime(_) => {
                add(&mut total, 64)?;
            }
            toml::Value::Boolean(_) => add(&mut total, 8)?,
            toml::Value::Array(values) => {
                add(&mut total, 8)?;
                for value in values {
                    // Arrays of tables emit a full [[ancestor.path]] for each
                    // element. Charging all elements also bounds mixed/nested
                    // arrays without depending on serializer layout choices.
                    add(&mut total, path_bytes.saturating_add(16))?;
                    add(&mut total, walk(value, path_bytes)?)?;
                }
            }
            toml::Value::Table(values) => {
                add(&mut total, 32)?;
                for (key, value) in values {
                    let mut child_path = path_bytes;
                    add(&mut child_path, string_bytes(key)?.saturating_add(1))?;
                    // Charge the full path even for scalar assignments, whose
                    // serializer only needs the leaf. Empty tables still pay
                    // their header, and wide trees pay for every repetition.
                    add(&mut total, child_path.saturating_add(16))?;
                    add(&mut total, walk(value, child_path)?)?;
                }
            }
        }
        Ok(total)
    }

    walk(value, 0)
}

fn push_diagnostic(diagnostics: &mut Vec<String>, diagnostic: std::fmt::Arguments<'_>) {
    use std::fmt::Write;
    if diagnostics.len() >= crate::config_budget::MAX_DIAGNOSTICS {
        return;
    }
    struct BoundedMessage(String);
    impl Write for BoundedMessage {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            let remaining = crate::config_budget::MAX_DIAGNOSTIC_BYTES - self.0.len();
            let mut end = text.len().min(remaining);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.0.push_str(&text[..end]);
            if end < text.len() {
                Err(std::fmt::Error)
            } else {
                Ok(())
            }
        }
    }
    let mut message = BoundedMessage(String::with_capacity(
        crate::config_budget::MAX_DIAGNOSTIC_BYTES,
    ));
    // Best-effort diagnostic projection: formatting stops at the byte cap,
    // which surfaces as a fmt::Error that is expected and carries nothing.
    message.write_fmt(diagnostic).unwrap_or_default();
    diagnostics.push(message.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    #[test]
    fn admission_encoding_bound_counts_repeated_ancestor_paths() {
        let parent = "p".repeat(5_500);
        let mut source = format!("[{parent}]\n");
        for index in 0..1_500 {
            writeln!(source, "k{index} = {{}}").expect("writing to String cannot fail");
        }
        assert!(crate::config_budget::scan(source.as_bytes()).is_ok());
        assert!(matches!(
            normalize_admission(&source),
            Err(NormalizeError::Budget(
                crate::config_budget::BudgetError::AggregateBytes
            ))
        ));
    }

    #[test]
    fn admission_encoding_bound_covers_wide_deep_and_escaped_documents() {
        let sources = [
            "x = \"a\\n\\t\\\"b\"\n",
            "[a]\nx = {}\ny = {}\n[a.b.c]\nz = [1, 2, 3]\n",
            "[[a.b]]\nx = 1\n[[a.b]]\ny = { z = {} }\n",
            "values = [[1,2], [3,4]]\n",
            "[\"quoted.key\"]\n\"\\t\" = \"\\u0000\"\n",
        ];
        for source in sources {
            let value: toml::Value = toml::from_str(source).unwrap();
            let bound = encoded_upper_bound(&value).unwrap();
            let serialized = toml::to_string(&value).unwrap();
            assert!(serialized.len() <= bound, "source={source:?} bound={bound}");
            assert!(normalize_admission(source).is_ok());
        }
    }

    #[test]
    fn legacy_project_tables_move_whole_and_malformed_shapes_stay_visible() {
        // Nested legacy values arrive under `project` intact, in sorted
        // diagnostic order, and the canonical table wins a shared slug.
        let out = normalize(
            r#"[project.shared]
root = "canonical"
[workspace.zeta]
root = "/z"
[workspace.zeta.env]
KEY = "value"
[workspace.alpha]
tags = ["a", "b"]
[workspace.shared]
root = "legacy"
"#,
        )
        .unwrap();
        let value: toml::Value = toml::from_str(&out.body).unwrap();
        assert!(value.get("workspace").is_none(), "{}", out.body);
        let project = value
            .get("project")
            .and_then(toml::Value::as_table)
            .unwrap();
        assert_eq!(project["shared"]["root"].as_str(), Some("canonical"));
        assert_eq!(project["zeta"]["root"].as_str(), Some("/z"));
        assert_eq!(project["zeta"]["env"]["KEY"].as_str(), Some("value"));
        assert_eq!(project["alpha"]["tags"].as_array().map(Vec::len), Some(2));
        assert_eq!(out.diagnostics.len(), 3, "{:?}", out.diagnostics);
        assert!(out.diagnostics[0].contains("`workspace.alpha`"));
        assert!(out.diagnostics[1].contains("duplicate config tables `project.shared`"));
        assert!(out.diagnostics[2].contains("`workspace.zeta`"));

        // A non-table `project` keeps the legacy table where strict
        // validation can see it, unchanged and undiagnosed.
        let out = normalize("project = 1\n[workspace.a]\nroot = \"/a\"\n").unwrap();
        let value: toml::Value = toml::from_str(&out.body).unwrap();
        assert_eq!(value["project"].as_integer(), Some(1));
        assert_eq!(value["workspace"]["a"]["root"].as_str(), Some("/a"));
        assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);

        // So does a non-table legacy value.
        let out = normalize("workspace = 1\n").unwrap();
        let value: toml::Value = toml::from_str(&out.body).unwrap();
        assert_eq!(value["workspace"].as_integer(), Some(1));
        assert!(value.get("project").is_none());
        assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    }

    #[test]
    fn normalize_project_tables_moves_legacy_values_without_copying_them() {
        let mut value: toml::Value = toml::from_str(
            r#"[workspace.zeta]
root = "/z"
[workspace.zeta.env]
KEY = "nested-value"
"#,
        )
        .unwrap();
        let root_ptr = value["workspace"]["zeta"]["root"]
            .as_str()
            .unwrap()
            .as_ptr();
        let key_ptr = value["workspace"]["zeta"]["env"]["KEY"]
            .as_str()
            .unwrap()
            .as_ptr();
        let mut diagnostics = Vec::new();
        normalize_project_tables(value.as_table_mut().unwrap(), &mut diagnostics);
        assert!(value.get("workspace").is_none());
        assert_eq!(
            value["project"]["zeta"]["root"]
                .as_str()
                .unwrap()
                .as_ptr(),
            root_ptr,
            "moving the legacy table must move its owned strings, not clone them"
        );
        assert_eq!(
            value["project"]["zeta"]["env"]["KEY"]
                .as_str()
                .unwrap()
                .as_ptr(),
            key_ptr
        );
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");

        // Restoring a legacy table beside a malformed `project` moves it back
        // without cloning while the original allocation is still live.
        let mut value: toml::Value =
            toml::from_str("project = 1\n[workspace.zeta]\nroot = \"/z\"\n").unwrap();
        let root_ptr = value["workspace"]["zeta"]["root"]
            .as_str()
            .unwrap()
            .as_ptr();
        let mut diagnostics = Vec::new();
        normalize_project_tables(value.as_table_mut().unwrap(), &mut diagnostics);
        assert_eq!(value["project"].as_integer(), Some(1));
        assert_eq!(
            value["workspace"]["zeta"]["root"]
                .as_str()
                .unwrap()
                .as_ptr(),
            root_ptr,
            "restoring the legacy table must move it, not clone it"
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[test]
    fn unterminated_string_is_a_parse_error_not_a_budget_refusal() {
        for source in ["a = \"abc\nb = 1\n", "a = 'abc", "a = \"\"\"abc\n"] {
            assert!(
                matches!(normalize_admission(source), Err(NormalizeError::Parse(_))),
                "{source:?}: {:?}",
                normalize_admission(source)
            );
            let message = normalize(source).unwrap_err();
            assert!(!message.contains("byte limit"), "{source:?}: {message}");
            assert!(message.starts_with("TOML syntax error"), "{source:?}: {message}");
        }
    }

    #[test]
    fn unterminated_string_diagnostic_locates_without_disclosing_the_value() {
        let sentinel = "private-account-sentinel";
        let source = format!("[[calendar.accounts]]\nusername = \"{sentinel}");
        let error = normalize_admission(&source).unwrap_err();
        let NormalizeError::Parse(message) = &error else {
            panic!("expected a parse error, got {error:?}");
        };
        assert!(
            message.contains("TOML syntax error at line 2, column 37"),
            "{message}"
        );
        assert!(!message.contains(sentinel), "{message}");
        assert!(!message.contains("username"), "{message}");

        // The tolerant loader returns and warns with the same located message.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, &source).unwrap();
        let (result, _, _) = crate::config_diagnostics::capture_quiet(|| {
            crate::config::Config::try_load_layered(
                &crate::config::MapEnv::default(),
                &[],
                Some(path.clone()),
            )
        });
        let Err(returned) = result else {
            panic!("unterminated string must be refused");
        };
        assert!(returned.contains("line 2, column 37"), "{returned}");
        assert!(!returned.contains(sentinel), "{returned}");
        assert!(!returned.contains("username"), "{returned}");

        let (_, warnings, _) = crate::config_diagnostics::capture_quiet(|| {
            crate::config::Config::load_layered(
                &crate::config::MapEnv::default(),
                &[],
                Some(path),
            )
        });
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("line 2, column 37")),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.contains(sentinel) && !warning.contains("username")),
            "{warnings:?}"
        );
    }

    #[test]
    fn canonical_values_win_and_diagnose_exact_paths() {
        let out = normalize(
            r#"projects_dir = "canonical"
workspaces_dir = "legacy"
[ui]
confirm_delete_project = false
confirm_delete_workspace = true
[project.alpha]
base_branch = "main"
[workspace.alpha]
base_branch = "legacy"
[workspace.beta]
base_branch = "develop"
"#,
        )
        .unwrap();
        let cfg: toml::Value = toml::from_str(&out.body).unwrap();
        assert_eq!(cfg["projects_dir"].as_str(), Some("canonical"));
        assert!(cfg.get("workspaces_dir").is_none());
        assert_eq!(cfg["ui"]["confirm_delete_project"].as_bool(), Some(false));
        assert!(cfg["project"].get("alpha").is_some());
        assert!(cfg["project"].get("beta").is_some());
        let loaded: crate::config::Config = toml::from_str(&out.body).unwrap();
        assert_eq!(loaded.workspaces_dir, "canonical");
        assert!(loaded.workspace.contains_key("beta"));
        let written = toml::to_string(&loaded).unwrap();
        assert!(written.contains("projects_dir ="));
        assert!(!written.contains("workspaces_dir ="));
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.contains("projects_dir") && d.contains("workspaces_dir"))
        );
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.contains("project.alpha") && d.contains("workspace.alpha"))
        );
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.contains("workspace.beta") && d.contains("project.beta"))
        );
    }

    #[test]
    fn canonical_key_accepts_legacy_dotted_names() {
        assert_eq!(canonical_key("workspaces_dir"), "projects_dir");
        assert_eq!(
            canonical_key("ui.confirm_delete_workspace"),
            "ui.confirm_delete_project"
        );
        assert_eq!(canonical_key("workspace.alpha.git"), "project.alpha.git");
        assert_eq!(
            canonical_key("tracker.workspace_id"),
            "tracker.workspace_id"
        );
    }

    #[test]
    fn removed_workflow_tables_are_stripped_with_one_warning() {
        let out = normalize(
            "[workflow]\ndefault = \"x\"\npaused = true\n[workflows.x]\nstart = \"a\"\n[[workflows.x.steps]]\nname = \"a\"\nkind = \"land\"\n[workflows.y]\n[[pipeline.stages]]\nname = \"code\"\nagent = \"claude\"\nprompt = \"Implement.\"\n",
        )
        .unwrap();
        assert_eq!(out.diagnostics.len(), 1, "{:?}", out.diagnostics);
        assert!(
            out.diagnostics[0].starts_with("deprecated config key `workflow`;"),
            "{:?}",
            out.diagnostics
        );
        let cfg: toml::Value = toml::from_str(&out.body).unwrap();
        assert!(cfg.get("workflow").is_none());
        assert!(cfg.get("workflows").is_none());
        // The kept chart passes through untouched.
        assert_eq!(cfg["pipeline"]["stages"][0]["name"].as_str(), Some("code"));

        let only_charts =
            normalize("[workflows.x]\n[[workflows.x.steps]]\nname = \"a\"\n").unwrap();
        assert_eq!(only_charts.diagnostics.len(), 1);
        assert!(only_charts.diagnostics[0].contains("`workflows`"));

        assert!(normalize("[pipeline]\n").unwrap().diagnostics.is_empty());
    }

    #[test]
    fn deprecated_key_warns_once() {
        let normalized = normalize("workspaces_dir = \"/legacy\"\n").unwrap();
        assert_eq!(
            normalized.diagnostics,
            vec![format!(
                "deprecated config key `workspaces_dir`; use `projects_dir` (accepted for {LEGACY_RELEASE_WINDOW} stable releases; removal: {LEGACY_REMOVAL_RELEASE})"
            )]
        );
    }
}
