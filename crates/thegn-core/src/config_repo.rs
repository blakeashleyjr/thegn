//! Repo-local configuration overlays.
//!
//! Repo overlays are intentionally the one untrusted configuration surface
//! with tri-format support.  This module keeps their candidate discovery and
//! parsing separate from the trusted TOML configuration and exposes the same
//! schema-driven validation substrate used by [`crate::config_validate`].

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::Deserialize;

use crate::config::{
    KeybindConfig, MetricsTarget, MetricsTargetKind, NotificationsOverlay, SandboxOverlay,
};
use crate::hooks::HooksConfig;

/// The formats accepted for repo-local overlays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayFormat {
    Toml,
    Yaml,
    Json,
}

impl OverlayFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Toml => "TOML",
            Self::Yaml => "YAML",
            Self::Json => "JSON",
        }
    }

    fn from_extension(extension: &str) -> Option<Self> {
        match extension {
            "toml" => Some(Self::Toml),
            "yaml" | "yml" => Some(Self::Yaml),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

impl std::fmt::Display for OverlayFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A readable repo overlay candidate. A sole candidate carries its body;
/// candidates in an ambiguous set carry only path/format because discovery
/// refuses the set without reading untrusted contents unnecessarily.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoOverlayCandidate {
    pub path: PathBuf,
    pub format: OverlayFormat,
    pub body: String,
}

/// An existing repo overlay candidate whose contents could not be read.
///
/// The error is kept so validation can explain why the candidate was omitted;
/// its contents are never retained or included in diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoOverlayUnreadableCandidate {
    pub path: PathBuf,
    pub error: String,
}

/// All readable and unreadable candidates. A single readable candidate may be
/// selected; multiple existing candidates are ambiguous and none is selected.
/// Unreadable files remain visible to validation and health reporting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoOverlayDiscovery {
    pub candidates: Vec<RepoOverlayCandidate>,
    pub unreadable: Vec<RepoOverlayUnreadableCandidate>,
}

impl RepoOverlayDiscovery {
    pub fn is_ambiguous(&self) -> bool {
        self.candidates.len() + self.unreadable.len() > 1
    }

    pub fn selected(&self) -> Option<&RepoOverlayCandidate> {
        (!self.is_ambiguous() && self.candidates.len() == 1).then(|| &self.candidates[0])
    }

    pub fn unreadable_candidates(&self) -> &[RepoOverlayUnreadableCandidate] {
        &self.unreadable
    }

    /// The path-only refusal message for a conflicting repo overlay.
    pub fn conflict_message(&self) -> Option<String> {
        if !self.is_ambiguous() {
            return None;
        }
        let paths = self
            .candidates
            .iter()
            .map(|candidate| candidate.path.display().to_string())
            .chain(
                self.unreadable
                    .iter()
                    .map(|candidate| candidate.path.display().to_string()),
            )
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "multiple repo overlay formats are present ({paths}); refusing to load any of them"
        ))
    }
}

/// A diagnostic produced by validating a repo overlay body.  `path` is a
/// dotted config path for value errors and is empty for document-level errors;
/// the host can prefix it with the owning file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoOverlayDiagnostic {
    pub format: OverlayFormat,
    pub path: String,
    pub message: String,
}

impl std::fmt::Display for RepoOverlayDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.path.is_empty() {
            write!(f, "{} {}", self.format, self.message)
        } else {
            write!(f, "{}: {}", self.path, self.message)
        }
    }
}

/// The shape of a repo-root `.thegn.*` file.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub(crate) struct RepoConfigFile {
    pub(crate) sandbox: SandboxOverlay,
    /// Repo-authored lifecycle hooks. These are trust-gated before execution.
    pub(crate) hooks: HooksConfig,
    pub(crate) keybinds: KeybindConfig,
    /// Per-repo notification routing overlay.
    pub(crate) notifications: NotificationsOverlay,
    /// Per-repo issue-tracker overlay.
    pub(crate) issues: crate::config_issues::IssuesOverlay,
    /// Selects a named environment for every worktree of this repo.
    pub(crate) env: String,
    /// Selects a `.devcontainer/<name>/devcontainer.json` variant. This is a
    /// preference only; it grants no trust for the selected file's contents.
    pub(crate) devcontainer: String,
    /// Metrics are present only so command collectors can be detected and
    /// refused; their targets never reach the running scraper.
    pub(crate) metrics: RepoMetricsOverlay,
}

#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub(crate) struct RepoMetricsOverlay {
    pub(crate) targets: Vec<MetricsTarget>,
}

/// Warnings for command collectors declared in an untrusted metrics overlay.
pub(crate) fn reject_overlay_command_collectors(targets: &[MetricsTarget]) -> Vec<String> {
    targets
        .iter()
        .filter(|t| t.kind == MetricsTargetKind::Command)
        .map(|t| {
            format!(
                "ignoring metrics target '{}': command collectors are global config only \
                 (a repo .thegn.* overlay cannot run commands)",
                t.name
            )
        })
        .collect()
}

/// Maximum source size accepted for a repo overlay.
const MAX_REPO_OVERLAY_BYTES: u64 = 1024 * 1024;

/// Discover every candidate before reading any candidate body. A sole
/// readable regular file is selected; multiple existing candidates are
/// refused without reading their bodies. Reads use a no-follow descriptor,
/// verify the opened file is regular, and enforce a source-size cap.
pub fn discover_repo_overlay(repo_root: &Path) -> RepoOverlayDiscovery {
    let mut paths = Vec::new();
    let mut unreadable = Vec::new();
    for extension in ["toml", "yaml", "yml", "json"] {
        let path = repo_root.join(format!(".thegn.{extension}"));
        let Some(format) = OverlayFormat::from_extension(extension) else {
            continue;
        };
        // `read_to_string` alone cannot distinguish an absent path from a
        // broken symlink (both commonly report NotFound). Inspect the
        // directory entry first so an existing but unreadable candidate is
        // never silently discarded, and so special files cannot block a
        // synchronous caller.
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                if error.kind() == std::io::ErrorKind::NotFound {
                    continue;
                }
                unreadable.push(RepoOverlayUnreadableCandidate {
                    path,
                    error: error.to_string(),
                });
                continue;
            }
        };
        if !metadata.file_type().is_file() {
            unreadable.push(RepoOverlayUnreadableCandidate {
                path,
                error: "candidate is not a regular file".to_string(),
            });
            continue;
        }
        paths.push((path, format));
    }

    let multiple = paths.len() + unreadable.len() > 1;
    let mut candidates = Vec::new();
    for (path, format) in paths {
        let result = (|| {
            let mut file = crate::fsperm::open_regular_file_nofollow(&path)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(std::io::Error::other("candidate is not a regular file"));
            }
            if multiple {
                return Ok(String::new());
            }
            let mut bytes = Vec::new();
            file.by_ref()
                .take(MAX_REPO_OVERLAY_BYTES + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_REPO_OVERLAY_BYTES {
                return Err(std::io::Error::other(format!(
                    "candidate exceeds the {MAX_REPO_OVERLAY_BYTES}-byte limit"
                )));
            }
            String::from_utf8(bytes)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })();
        match result {
            Ok(body) => candidates.push(RepoOverlayCandidate { path, format, body }),
            Err(error) => unreadable.push(RepoOverlayUnreadableCandidate {
                path,
                error: error.to_string(),
            }),
        }
    }
    RepoOverlayDiscovery {
        candidates,
        unreadable,
    }
}

/// Parse a repo overlay into the format-neutral JSON value used by the schema
/// walker.  This function is pure with respect to the supplied body.
pub fn parse_overlay_value(body: &str, format: OverlayFormat) -> Result<serde_json::Value, String> {
    match format {
        OverlayFormat::Toml => {
            let value: toml::Value = toml::from_str(body).map_err(|e| e.to_string())?;
            serde_json::to_value(value).map_err(|e| e.to_string())
        }
        OverlayFormat::Yaml => {
            serde_saphyr::from_str::<serde_json::Value>(body).map_err(|e| e.to_string())
        }
        OverlayFormat::Json => serde_json::from_str(body).map_err(|e| e.to_string()),
    }
}

pub(crate) fn parse_repo_config(
    body: &str,
    format: OverlayFormat,
) -> Result<RepoConfigFile, String> {
    match format {
        OverlayFormat::Toml => toml::from_str(body).map_err(|e| e.to_string()),
        OverlayFormat::Yaml => serde_saphyr::from_str(body).map_err(|e| e.to_string()),
        OverlayFormat::Json => serde_json::from_str(body).map_err(|e| e.to_string()),
    }
}

/// Return the command-collector refusals for an already-discovered candidate.
///
/// The host health collector already owns the candidate body and format, so it
/// can apply the same trust rule without starting a second discovery/read
/// path. Syntax and schema problems are reported by [`validate_repo_overlay`];
/// an unparseable body therefore produces no additional refusal warning here.
pub fn repo_command_collector_warnings_for_overlay(
    body: &str,
    format: OverlayFormat,
) -> Vec<String> {
    parse_repo_config(body, format)
        .map(|overlay| reject_overlay_command_collectors(&overlay.metrics.targets))
        .unwrap_or_default()
}

/// Return launch-parity warnings for malformed repo overlay sandbox mounts.
/// These entries are advisory because launch currently drops malformed mounts.
pub fn repo_overlay_mount_warnings(body: &str, format: OverlayFormat) -> Vec<String> {
    let Ok(overlay) = parse_repo_config(body, format) else {
        return Vec::new();
    };
    overlay
        .sandbox
        .mounts
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, spec)| {
            crate::sandbox_mounts::parse_mount_checked(&spec)
                .err()
                .map(|error| {
                    format!("sandbox.mounts[{index}] `{spec}`: {error} — the entry is ignored")
                })
        })
        .collect()
}

/// Validate a repo overlay against the actual `RepoConfigFile` schema.
///
/// Loading remains tolerant: callers that only need effective values may keep
/// using the tolerant repo-overlay loader, while validation callers get all syntax,
/// unknown-key, enum, and type diagnostics without format-specific branches.
pub fn validate_repo_overlay(body: &str, format: OverlayFormat) -> Vec<RepoOverlayDiagnostic> {
    let value = match parse_overlay_value(body, format) {
        Ok(value) => value,
        Err(error) => {
            return vec![RepoOverlayDiagnostic {
                format,
                path: String::new(),
                message: format!("syntax error: {error}"),
            }];
        }
    };

    crate::config_validate::validate_schema_value::<RepoConfigFile>(&value)
        .into_iter()
        .map(|message| {
            let (path, message) = message
                .split_once(": ")
                .map_or((String::new(), message.clone()), |(path, message)| {
                    (path.to_string(), message.to_string())
                });
            RepoOverlayDiagnostic {
                format,
                path,
                message,
            }
        })
        .collect()
}

/// Load the single repo overlay, preserving the tolerant behavior used by the
/// compositor. Ambiguous or malformed candidates are ignored.
pub(crate) fn load_repo_overlay(repo_root: &Path) -> Option<RepoConfigFile> {
    let discovery = discover_repo_overlay(repo_root);
    warn_about_conflict(&discovery);
    let candidate = discovery.selected()?;
    match parse_repo_config(&candidate.body, candidate.format) {
        Ok(config) => Some(config),
        Err(error) => {
            crate::config::config_warn(&format!(
                "{}: parse error: {error}; ignoring",
                candidate.path.display()
            ));
            None
        }
    }
}

fn warn_about_conflict(discovery: &RepoOverlayDiscovery) {
    let Some(warning) = discovery.conflict_message() else {
        return;
    };
    static WARNED: OnceLock<Mutex<std::collections::BTreeSet<String>>> = OnceLock::new();
    let warned = WARNED.get_or_init(|| Mutex::new(std::collections::BTreeSet::new()));
    let Ok(mut warned) = warned.lock() else {
        return;
    };
    let warning_key = warning.clone();
    if !warned.insert(warning_key) {
        return;
    }
    crate::config::config_warn(&warning);
}

/// A repo-root overlay that exists but failed to parse.
#[derive(Debug, Clone)]
pub struct RepoOverlayParseError {
    pub path: PathBuf,
    pub error: String,
    pub selected_env: String,
}

impl std::fmt::Display for RepoOverlayParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "repo overlay {} failed to parse: {}",
            self.path.display(),
            self.error
        )
    }
}

impl std::error::Error for RepoOverlayParseError {}

/// Return a parse error for the single selected candidate, if any. Ambiguous
/// candidates are not selected.
pub fn repo_overlay_parse_error(repo_root: &Path) -> Option<RepoOverlayParseError> {
    let discovery = discover_repo_overlay(repo_root);
    let candidate = discovery.selected()?;
    parse_repo_config(&candidate.body, candidate.format)
        .err()
        .map(|error| RepoOverlayParseError {
            path: candidate.path.clone(),
            error,
            selected_env: lenient_env_selector(&candidate.body),
        })
}

/// Best-effort extraction of a top-level `env = "VALUE"` or `env: VALUE`
/// selector from malformed overlay text.
pub(crate) fn lenient_env_selector(text: &str) -> String {
    for line in text.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("env") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('=').or_else(|| rest.strip_prefix(':')) else {
            continue;
        };
        let value = rest.trim().trim_matches('"').trim_matches('\'').trim();
        if !value.is_empty() && !value.starts_with('{') && !value.starts_with('[') {
            return value.to_string();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &[(OverlayFormat, &str)] = &[
        (OverlayFormat::Toml, "[sandbox]\nenabled = true\n"),
        (OverlayFormat::Yaml, "sandbox:\n  enabled: true\n"),
        (OverlayFormat::Json, r#"{"sandbox":{"enabled":true}}"#),
    ];

    #[test]
    fn valid_repo_documents_are_accepted_in_all_formats() {
        for (format, body) in VALID {
            assert!(
                validate_repo_overlay(body, *format).is_empty(),
                "{format}: {body:?}"
            );
        }
    }

    #[test]
    fn yaml_overlay_value_matches_its_toml_twin() {
        let toml = "[sandbox]\nenabled = true\nlabel = \"dev\"\nports = [8080, 9090]\n\n[sandbox.nested]\ndepth = 2\n";
        let yaml = "sandbox:\n  enabled: true\n  label: dev\n  ports: [8080, 9090]\n  nested:\n    depth: 2\n";
        let from_toml = parse_overlay_value(toml, OverlayFormat::Toml).unwrap();
        let from_yaml = parse_overlay_value(yaml, OverlayFormat::Yaml).unwrap();
        assert_eq!(from_yaml, from_toml);
        for (format, body) in VALID {
            assert!(
                parse_repo_config(body, *format).is_ok(),
                "{format}: {body:?}"
            );
        }
    }

    #[test]
    fn yaml_overlay_duplicate_key_is_a_syntax_error() {
        let body = "sandbox:\n  enabled: true\n  enabled: false\n";
        assert!(parse_overlay_value(body, OverlayFormat::Yaml).is_err());
        assert!(parse_repo_config(body, OverlayFormat::Yaml).is_err());
    }

    #[test]
    fn syntax_errors_name_the_source_format() {
        for (format, body) in [
            (OverlayFormat::Toml, "[sandbox\n"),
            (OverlayFormat::Yaml, "sandbox: [\n"),
            (OverlayFormat::Json, "{\"sandbox\":}"),
        ] {
            let errors = validate_repo_overlay(body, format);
            assert_eq!(errors.len(), 1, "{format}: {errors:?}");
            assert_eq!(errors[0].format, format);
            assert!(errors[0].path.is_empty());
            assert!(errors[0].message.starts_with("syntax error:"));
        }
    }

    #[test]
    fn unknown_top_level_keys_are_reported() {
        for (format, body) in [
            (OverlayFormat::Toml, "mystery = true\n"),
            (OverlayFormat::Yaml, "mystery: true\n"),
            (OverlayFormat::Json, r#"{"mystery":true}"#),
        ] {
            let errors = validate_repo_overlay(body, format);
            assert!(
                errors
                    .iter()
                    .any(|e| e.path == "mystery" && e.message == "unknown key"),
                "{format}: {errors:?}"
            );
        }
    }

    #[test]
    fn nested_typos_include_a_nearest_key_hint() {
        for (format, body) in [
            (OverlayFormat::Toml, "[sandbox]\nenabld = true\n"),
            (OverlayFormat::Yaml, "sandbox:\n  enabld: true\n"),
            (OverlayFormat::Json, r#"{"sandbox":{"enabld":true}}"#),
        ] {
            let errors = validate_repo_overlay(body, format);
            assert!(
                errors
                    .iter()
                    .any(|e| { e.path == "sandbox.enabld" && e.message.contains("enabled") }),
                "{format}: {errors:?}"
            );
        }
    }

    #[test]
    fn type_errors_name_path_expected_and_actual_types() {
        for (format, body) in [
            (OverlayFormat::Toml, "[sandbox]\nenabled = \"yes\"\n"),
            (OverlayFormat::Yaml, "sandbox:\n  enabled: \"yes\"\n"),
            (OverlayFormat::Json, r#"{"sandbox":{"enabled":"yes"}}"#),
        ] {
            let errors = validate_repo_overlay(body, format);
            assert!(
                errors.iter().any(|e| {
                    e.path == "sandbox.enabled" && e.message == "expected boolean, got string"
                }),
                "{format}: {errors:?}"
            );
        }
    }

    #[test]
    fn explicit_null_is_accepted_for_optional_overlay_fields() {
        for (format, body) in [
            (OverlayFormat::Yaml, "sandbox:\n  remote: null\n"),
            (OverlayFormat::Json, r#"{"sandbox":{"remote":null}}"#),
        ] {
            assert!(
                validate_repo_overlay(body, format).is_empty(),
                "{format}: {body:?}"
            );
        }
    }

    #[test]
    fn multiple_repo_overlay_formats_are_refused_and_named() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".thegn.toml"),
            "[sandbox]\nenabled = true\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".thegn.yaml"),
            "sandbox:\n  enabled: true\n",
        )
        .unwrap();
        let discovery = discover_repo_overlay(dir.path());
        assert!(discovery.selected().is_none());
        assert_eq!(discovery.candidates.len(), 2);
        assert_eq!(discovery.candidates[1].path, dir.path().join(".thegn.yaml"));
        assert!(discovery.candidates[1].body.is_empty());
        let warning = discovery.conflict_message().unwrap();
        assert!(warning.contains(&dir.path().join(".thegn.toml").display().to_string()));
        assert!(warning.contains(&dir.path().join(".thegn.yaml").display().to_string()));
        assert!(warning.contains("refusing to load"));
        assert!(!warning.contains("enabled = true"));
    }

    #[test]
    fn ambiguous_repo_overlay_is_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".thegn.toml"), "env = \"toml-env\"\n").unwrap();
        std::fs::write(dir.path().join(".thegn.json"), r#"{"env":"json-env"}"#).unwrap();

        assert!(load_repo_overlay(dir.path()).is_none());
    }

    #[test]
    fn command_collector_refusal_uses_an_already_read_overlay_body() {
        let warnings = repo_command_collector_warnings_for_overlay(
            r#"
                [[metrics.targets]]
                name = "repo-command"
                kind = "command"
                command = ["should-not-run"]
            "#,
            OverlayFormat::Toml,
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("repo-command"));
    }

    #[test]
    fn discovery_refuses_multiple_candidates_when_one_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        // A directory at the candidate path reliably exercises a read failure
        // even when tests run with elevated permissions.
        std::fs::create_dir(dir.path().join(".thegn.toml")).unwrap();
        std::fs::write(dir.path().join(".thegn.yaml"), "sandbox: {}\n").unwrap();

        let discovery = discover_repo_overlay(dir.path());
        assert!(discovery.selected().is_none());
        assert!(discovery.is_ambiguous());
        assert!(
            discovery
                .conflict_message()
                .unwrap()
                .contains(&dir.path().join(".thegn.toml").display().to_string())
        );
        assert_eq!(discovery.unreadable_candidates().len(), 1);
        assert_eq!(
            discovery.unreadable_candidates()[0].path,
            dir.path().join(".thegn.toml")
        );
        assert!(!discovery.unreadable_candidates()[0].error.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn discovery_retains_broken_symlink_candidates() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("missing-config.toml", dir.path().join(".thegn.toml")).unwrap();

        let discovery = discover_repo_overlay(dir.path());
        assert!(discovery.selected().is_none());
        assert_eq!(discovery.unreadable_candidates().len(), 1);
        assert_eq!(
            discovery.unreadable_candidates()[0].path,
            dir.path().join(".thegn.toml")
        );
    }

    #[cfg(unix)]
    #[test]
    fn discovery_rejects_symlinked_candidates_even_when_target_is_readable() {
        let dir = tempfile::tempdir().unwrap();
        for extension in ["toml", "yaml", "yml", "json"] {
            let target = dir.path().join(format!("outside.{extension}"));
            std::fs::write(&target, "sandbox: {}\n").unwrap();
            std::os::unix::fs::symlink(&target, dir.path().join(format!(".thegn.{extension}")))
                .unwrap();
        }
        let discovery = discover_repo_overlay(dir.path());
        assert!(discovery.selected().is_none());
        assert_eq!(discovery.unreadable_candidates().len(), 4);
        for extension in ["toml", "yaml", "yml", "json"] {
            assert!(discovery.unreadable_candidates().iter().any(|candidate| {
                candidate
                    .path
                    .extension()
                    .is_some_and(|ext| ext == extension)
            }));
        }
    }

    #[test]
    fn oversized_repo_candidates_are_rejected_across_formats() {
        let dir = tempfile::tempdir().unwrap();
        for (extension, body) in [("toml", "#"), ("yaml", "#"), ("yml", "#"), ("json", " ")] {
            let path = dir.path().join(format!(".thegn.{extension}"));
            std::fs::write(&path, body.repeat(MAX_REPO_OVERLAY_BYTES as usize + 1)).unwrap();
            let discovery = discover_repo_overlay(dir.path());
            assert!(discovery.selected().is_none(), "{extension}");
            assert!(discovery.unreadable_candidates().iter().any(|candidate| {
                candidate.path == path && candidate.error.contains("byte limit")
            }));
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn yaml_alias_expansion_bomb_hits_the_parser_default_budget() {
        let mut body = String::from("anchor: &items [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]\nexpanded: [");
        for index in 0..110_000 {
            if index != 0 {
                body.push(',');
            }
            body.push_str("*items");
        }
        body.push_str("]\n");
        let error = parse_overlay_value(&body, OverlayFormat::Yaml).unwrap_err();
        assert!(error.contains("limit"), "{error}");
    }

    #[test]
    fn repo_overlay_mount_warnings_reports_malformed_entries() {
        assert!(repo_overlay_mount_warnings("[sandbox\n", OverlayFormat::Toml).is_empty());
        for (format, body) in [
            (
                OverlayFormat::Toml,
                "[sandbox]\nmounts = [\"/x:rw:extra\", \"/x:relative:ro\", \"/data:/data:ro\"]\n",
            ),
            (
                OverlayFormat::Yaml,
                "sandbox:\n  mounts: [\"/x:rw:extra\", \"/x:relative:ro\", \"/data:/data:ro\"]\n",
            ),
        ] {
            let warnings = repo_overlay_mount_warnings(body, format);
            assert_eq!(warnings.len(), 2, "{format}: {warnings:?}");
            assert!(warnings[0].contains("sandbox.mounts[0] `/x:rw:extra`"));
            assert!(warnings[0].contains("entry is ignored"));
            assert!(warnings[1].contains("sandbox.mounts[1] `/x:relative:ro`"));
            assert!(
                warnings
                    .iter()
                    .all(|warning| !warning.contains("/data:/data:ro"))
            );
        }
    }
}
