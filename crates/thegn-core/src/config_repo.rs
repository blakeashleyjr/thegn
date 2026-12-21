//! Repo-local configuration overlays.
//!
//! Repo overlays are intentionally the one untrusted configuration surface
//! with tri-format support.  This module keeps their candidate discovery and
//! parsing separate from the trusted TOML configuration and exposes the same
//! schema-driven validation substrate used by [`crate::config_validate`].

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

/// Read an untrusted repo overlay with the same byte cap as tolerant user
/// config sources. Reading through `take(limit + 1)` bounds memory even when
/// the file grows after its metadata was observed.
fn read_capped_overlay(path: &Path) -> Result<String, String> {
    use std::io::Read;

    let limit = crate::config_budget::MAX_SOURCE_BYTES;
    // No-follow regular-file open: a candidate swapped for a symlink or FIFO
    // after discovery's lstat is refused instead of followed or blocked on.
    let file =
        crate::fsperm::open_regular_file_nofollow(path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > limit {
        return Err(format!("overlay exceeds its {limit}-byte read limit"));
    }
    String::from_utf8(bytes).map_err(|error| error.to_string())
}

/// Discover every candidate before reading any candidate body. A sole
/// readable regular file is selected; multiple existing candidates are
/// refused without reading their bodies. Reads use a no-follow descriptor,
/// verify the opened file is regular, and enforce the shared source-size cap.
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
        // Ambiguous candidates are only proven regular (no-follow open); their
        // bodies are never read.
        let result = if multiple {
            crate::fsperm::open_regular_file_nofollow(&path)
                .map(|_| String::new())
                .map_err(|error| error.to_string())
        } else {
            read_capped_overlay(&path)
        };
        match result {
            Ok(body) => candidates.push(RepoOverlayCandidate { path, format, body }),
            Err(error) => unreadable.push(RepoOverlayUnreadableCandidate { path, error }),
        }
    }
    RepoOverlayDiscovery {
        candidates,
        unreadable,
    }
}

#[cfg(test)]
fn read_overlay_candidate(path: &Path) -> std::io::Result<String> {
    read_capped_overlay(path).map_err(std::io::Error::other)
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
    if let Err(failure) = parse_repo_config_located(body, format)
        && failure.kind == "syntax error"
    {
        return vec![RepoOverlayDiagnostic {
            format,
            path: String::new(),
            message: failure.to_string(),
        }];
    }
    let value = match parse_overlay_value(body, format) {
        Ok(value) => value,
        Err(_) => {
            // `parse_repo_config_located` already caught syntax errors above;
            // keep this fallback value-free and located too.
            let failure = RepoParseFailure {
                position: overlay_syntax_position(body, format),
                kind: "syntax error",
            };
            return vec![RepoOverlayDiagnostic {
                format,
                path: String::new(),
                message: failure.to_string(),
            }];
        }
    };

    let mut diagnostics: Vec<_> =
        crate::config_validate::validate_schema_value_structured::<RepoConfigFile>(&value)
            .into_iter()
            .map(|diagnostic| RepoOverlayDiagnostic {
                format,
                path: diagnostic.path,
                message: diagnostic.message,
            })
            .collect();
    if let Ok(overlay) = parse_repo_config(body, format) {
        diagnostics.extend(
            overlay
                .notifications
                .validate_rules("notifications.rules")
                .into_iter()
                .map(|message| {
                    let (path, message) = message
                        .split_once(" = ")
                        .map_or((String::new(), message.clone()), |(path, detail)| {
                            (path.to_string(), detail.to_string())
                        });
                    RepoOverlayDiagnostic {
                        format,
                        path,
                        message,
                    }
                }),
        );
        if let Some(dnd) = overlay.notifications.dnd {
            diagnostics.extend(
                crate::config_validate::invalid_dnd_window_warnings(
                    "notifications.dnd.windows",
                    &dnd.windows,
                )
                .into_iter()
                .map(|message| {
                    let (path, message) = message
                        .split_once(" = ")
                        .map_or((String::new(), message.clone()), |(path, detail)| {
                            (path.to_string(), detail.to_string())
                        });
                    RepoOverlayDiagnostic {
                        format,
                        path,
                        message,
                    }
                }),
            );
        }
    }
    diagnostics
}

/// Load the single repo overlay, preserving the tolerant behavior used by the
/// compositor. Ambiguous or malformed candidates are ignored.
pub(crate) fn load_repo_overlay(repo_root: &Path) -> Option<RepoConfigFile> {
    let discovery = discover_repo_overlay(repo_root);
    warn_about_conflict(&discovery);
    let candidate = discovery.selected()?;
    match parse_repo_config_located(&candidate.body, candidate.format) {
        Ok(config) => Some(config),
        Err(failure) => {
            crate::config::config_warn(&format!(
                "{}: parse error ({failure}); ignoring",
                candidate.path.display()
            ));
            None
        }
    }
}

/// A value-free description of a repo overlay that failed to parse: only the
/// position and a fixed error class.  Parser messages and rendered source
/// snippets are deliberately dropped because a malformed line can hold a
/// credential in a shape the log redactor does not recognise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RepoParseFailure {
    position: Option<(u64, u64)>,
    kind: &'static str,
}

impl std::fmt::Display for RepoParseFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.kind)?;
        if let Some((line, column)) = self.position {
            write!(f, " at line {line}, column {column}")?;
        }
        Ok(())
    }
}

fn parse_repo_config_located(
    body: &str,
    format: OverlayFormat,
) -> Result<RepoConfigFile, RepoParseFailure> {
    let typed_position = match format {
        OverlayFormat::Toml => match toml::from_str(body) {
            Ok(config) => return Ok(config),
            Err(error) => error.span().and_then(|span| line_column(body, span.start)),
        },
        OverlayFormat::Yaml => match serde_saphyr::from_str(body) {
            Ok(config) => return Ok(config),
            Err(error) => error
                .location()
                .map(|location| (location.line(), location.column())),
        },
        OverlayFormat::Json => match serde_json::from_str(body) {
            Ok(config) => return Ok(config),
            Err(error) => (error.line() > 0).then(|| (error.line() as u64, error.column() as u64)),
        },
    };
    // A document that parses as plain data failed only against the schema.
    // If plain parsing also fails, use that syntax error's own location rather
    // than the earlier typed-deserialization failure's position.
    let (position, kind) = match parse_overlay_value(body, format) {
        Ok(_) => (typed_position, "schema error"),
        Err(_) => (overlay_syntax_position(body, format), "syntax error"),
    };
    Err(RepoParseFailure { position, kind })
}

fn overlay_syntax_position(body: &str, format: OverlayFormat) -> Option<(u64, u64)> {
    match format {
        OverlayFormat::Toml => toml::from_str::<toml::Value>(body)
            .err()?
            .span()
            .and_then(|span| line_column(body, span.start)),
        OverlayFormat::Yaml => serde_saphyr::from_str::<serde_json::Value>(body)
            .err()?
            .location()
            .map(|location| (location.line(), location.column())),
        OverlayFormat::Json => {
            let error = serde_json::from_str::<serde_json::Value>(body).err()?;
            (error.line() > 0).then(|| (error.line() as u64, error.column() as u64))
        }
    }
}

/// 1-based line and character column of a byte offset into `body`.
fn line_column(body: &str, offset: usize) -> Option<(u64, u64)> {
    let before = body.get(..offset)?;
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    Some((line as u64, column as u64))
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
    // Discovery falls through unreadable candidates so ordinary config loads
    // remain tolerant. Admission must not do that for a size-rejected winner:
    // its sandbox policy may be the one the queued agent is required to honor.
    if let Some(rejected) = discovery.unreadable_candidates().iter().find(|unreadable| {
        unreadable.error.contains("-byte read limit")
            && discovery.selected().is_none_or(|selected| {
                overlay_precedence(&unreadable.path) < overlay_precedence(&selected.path)
            })
    }) {
        return Some(RepoOverlayParseError {
            path: rejected.path.clone(),
            error: rejected.error.clone(),
            selected_env: String::new(),
        });
    }
    let candidate = discovery.selected()?;
    parse_repo_config_located(&candidate.body, candidate.format)
        .err()
        .map(|failure| RepoOverlayParseError {
            path: candidate.path.clone(),
            error: failure.to_string(),
            selected_env: lenient_env_selector(&candidate.body, candidate.format),
        })
}

fn overlay_precedence(path: &Path) -> usize {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("toml") => 0,
        Some("yaml") => 1,
        Some("yml") => 2,
        Some("json") => 3,
        _ => usize::MAX,
    }
}

/// Consume a JSON string token after its opening quote and return the raw
/// quoted substring, or `None` when the token is unterminated.
fn json_string_token(chars: &mut std::str::Chars<'_>) -> Option<String> {
    let mut raw = String::from("\"");
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                raw.push('"');
                return Some(raw);
            }
            '\\' => {
                raw.push('\\');
                match chars.next() {
                    Some(escaped) => raw.push(escaped),
                    None => return None,
                }
            }
            _ => raw.push(c),
        }
    }
    None
}

/// Best-effort extraction of a top-level `"env": "VALUE"` selector from
/// malformed JSON overlay text: the first string member named `env` of the
/// root object. Members of nested objects and arrays are not the selector.
fn lenient_json_env_selector(text: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Start,
        Key,
        Colon,
        Value,
        AfterValue,
        Closed,
    }

    let mut state = State::Start;
    let mut depth = 0usize;
    // Whether the root member whose value is being read is named `env`.
    let mut key_is_env = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if state == State::Closed {
            break;
        }
        if depth > 1 {
            match c {
                '"' => {
                    if json_string_token(&mut chars).is_none() {
                        return String::new();
                    }
                }
                '{' | '[' => depth += 1,
                '}' | ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 1 {
                        state = State::AfterValue;
                    }
                }
                _ => {}
            }
            continue;
        }
        match state {
            State::Start => {
                if !c.is_whitespace() {
                    if c != '{' {
                        return String::new();
                    }
                    depth = 1;
                    state = State::Key;
                }
            }
            State::Key => match c {
                c if c.is_whitespace() || c == ',' => {}
                '}' => state = State::Closed,
                '"' => {
                    let Some(raw) = json_string_token(&mut chars) else {
                        return String::new();
                    };
                    let decoded: String = serde_json::from_str(&raw).unwrap_or_default();
                    key_is_env = decoded == "env";
                    state = State::Colon;
                }
                _ => {}
            },
            State::Colon => match c {
                c if c.is_whitespace() => {}
                ':' => state = State::Value,
                _ => {}
            },
            State::Value => match c {
                c if c.is_whitespace() => {}
                '"' => {
                    let Some(raw) = json_string_token(&mut chars) else {
                        return String::new();
                    };
                    let decoded: String = serde_json::from_str(&raw).unwrap_or_default();
                    if key_is_env {
                        let value = decoded.trim();
                        if !value.is_empty() {
                            return value.to_string();
                        }
                    }
                    key_is_env = false;
                    state = State::AfterValue;
                }
                '{' | '[' => depth += 1,
                '}' => state = State::Closed,
                _ => state = State::AfterValue,
            },
            State::AfterValue => match c {
                c if c.is_whitespace() => {}
                ',' => {
                    key_is_env = false;
                    state = State::Key;
                }
                '}' => state = State::Closed,
                _ => {}
            },
            State::Closed => {}
        }
    }
    String::new()
}

/// Best-effort extraction of a top-level `env = "VALUE"`, `env: VALUE` or
/// JSON `"env": "VALUE"` selector from malformed overlay text.
///
/// Only top-level keys count: a TOML `env =` after the first `[table]`
/// header, a YAML `env:` more indented than the document's root mapping, or a
/// JSON `"env"` member of a nested object belongs to a nested table. A
/// trailing `# comment` is not part of the value.
pub(crate) fn lenient_env_selector(text: &str, format: OverlayFormat) -> String {
    if format == OverlayFormat::Json {
        return lenient_json_env_selector(text);
    }
    let mut in_toml_table = false;
    let yaml_root_indent = (format == OverlayFormat::Yaml)
        .then(|| {
            text.lines()
                .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
                .map(|line| line.len() - line.trim_start().len())
                .min()
        })
        .flatten();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_toml_table = true;
            continue;
        }
        let Some(rest) = t.strip_prefix("env") else {
            continue;
        };
        let rest = rest.trim_start();
        let rest = if let Some(rest) = rest.strip_prefix('=') {
            if in_toml_table {
                continue;
            }
            rest
        } else if let Some(rest) = rest.strip_prefix(':') {
            if format != OverlayFormat::Yaml
                || yaml_root_indent != Some(line.len() - line.trim_start().len())
            {
                continue;
            }
            rest
        } else {
            continue;
        };
        let rest = rest.trim();
        let value = match rest.chars().next() {
            Some('"') if format == OverlayFormat::Toml && rest.starts_with("\"\"\"") => {
                rest[3..].split("\"\"\"").next().unwrap_or("")
            }
            Some(quote @ ('"' | '\'')) => rest[1..].split(quote).next().unwrap_or(""),
            _ => rest.split(" #").next().unwrap_or(""),
        }
        .trim();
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
            assert!(errors[0].message.starts_with("syntax error"));
        }
    }

    #[test]
    fn validation_does_not_echo_malformed_overlay_source_text() {
        let body = "env = \"sprites\"\ntoken = \"OVERLAY_SENTINEL\" trailing\n";
        let errors = validate_repo_overlay(body, OverlayFormat::Toml);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].path.is_empty());
        assert!(
            errors[0].message.contains("syntax error at line 2, column"),
            "{errors:?}"
        );
        assert!(!errors[0].to_string().contains("OVERLAY_SENTINEL"), "{errors:?}");
    }

    #[test]
    fn public_parse_error_does_not_echo_malformed_overlay_source_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".thegn.toml");
        std::fs::write(
            &path,
            "env = \"sprites\"\ntoken = \"OVERLAY_SENTINEL\" trailing\n",
        )
        .unwrap();

        let error = repo_overlay_parse_error(dir.path()).unwrap();
        assert_eq!(error.path, path);
        assert_eq!(error.selected_env, "sprites");
        assert!(
            error.error.contains("syntax error at line 2, column"),
            "{error:?}"
        );
        assert!(!error.error.contains("OVERLAY_SENTINEL"), "{error:?}");
    }

    #[test]
    fn malformed_overlay_warning_has_path_and_location_without_source_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".thegn.toml");
        std::fs::write(&path, "env = \"OVERLAY_SENTINEL\" trailing\n").unwrap();

        let (loaded, warnings, _) =
            crate::config_diagnostics::capture_quiet(|| load_repo_overlay(dir.path()));

        assert!(loaded.is_none());
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains(&path.display().to_string()),
            "{warnings:?}"
        );
        assert!(
            warnings[0].contains("parse error (syntax error at line 1, column"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("; ignoring"), "{warnings:?}");
        assert!(!warnings[0].contains("OVERLAY_SENTINEL"), "{warnings:?}");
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
    fn diagnostic_paths_are_not_resplit_on_colon_space() {
        // A quoted key containing ": " used to be split at its first ": ",
        // yielding path "odd" and message "key: unknown key".
        for (format, body) in [
            (OverlayFormat::Toml, "\"odd: key\" = true\n"),
            (OverlayFormat::Yaml, "\"odd: key\": true\n"),
            (OverlayFormat::Json, r#"{"odd: key":true}"#),
        ] {
            let errors = validate_repo_overlay(body, format);
            assert!(
                errors
                    .iter()
                    .any(|e| e.path == "\"odd: key\"" && e.message == "unknown key"),
                "{format}: {errors:?}"
            );
        }
        // A document-level diagnostic carries an empty path and its complete
        // type error message.
        let errors = validate_repo_overlay("[1]", OverlayFormat::Json);
        assert!(!errors.is_empty(), "{errors:?}");
        for e in &errors {
            assert!(e.path.is_empty(), "{e:?}");
            assert_eq!(e.message, "expected table/object, got array", "{e:?}");
        }
    }

    #[test]
    fn invalid_dnd_windows_are_reported_for_repo_overlays() {
        let diagnostics = validate_repo_overlay(
            "[notifications.dnd]\nenabled = true\nwindows = [\"22:00-24:30\"]\n",
            OverlayFormat::Toml,
        );
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.path == "notifications.dnd.windows[0]"
                    && diagnostic.message.contains("is not a window")
                    && diagnostic.message.contains("it is ignored")
            }),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn repo_overlay_cannot_set_serve_iroh() {
        // `[serve]` (and so `[serve.iroh]`) is global user config only.
        for (format, body) in [
            (OverlayFormat::Toml, "[serve.iroh]\nrelay = \"n0\"\n"),
            (OverlayFormat::Yaml, "serve:\n  iroh:\n    relay: n0\n"),
            (OverlayFormat::Json, r#"{"serve":{"iroh":{"relay":"n0"}}}"#),
        ] {
            let errors = validate_repo_overlay(body, format);
            assert!(
                errors.iter().any(|e| e.path == "serve"),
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
    fn untrusted_repo_overlay_cannot_grant_native_pane_credentials() {
        let diagnostics = validate_repo_overlay(
            r#"
                [env.sprites.provider]
                provider = "sprites"
                api_key_env = "SPRITES_TOKEN"
                [[env.sprites.provider.native_pane_credential_grants]]
                provider = "sprites"
                account = "SPRITES_TOKEN"
                categories = ["passthrough", "nix-config", "uploaded-account"]
            "#,
            OverlayFormat::Toml,
        );
        assert!(!diagnostics.is_empty());
        assert!(
            diagnostics
                .iter()
                .any(|d| d.path.contains("env") || d.message.contains("unknown"))
        );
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

    #[test]
    fn discovery_refuses_oversized_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let oversized = vec![b' '; crate::config_budget::MAX_SOURCE_BYTES + 1];
        std::fs::write(dir.path().join(".thegn.toml"), oversized).unwrap();

        let discovery = discover_repo_overlay(dir.path());
        assert!(discovery.selected().is_none());
        assert_eq!(discovery.unreadable_candidates().len(), 1);
        let unreadable = &discovery.unreadable_candidates()[0];
        assert_eq!(unreadable.path, dir.path().join(".thegn.toml"));
        assert!(
            unreadable.error.contains("read limit"),
            "{}",
            unreadable.error
        );
    }

    #[cfg(unix)]
    #[test]
    fn discovery_open_rejects_candidate_replaced_with_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let candidate = dir.path().join(".thegn.toml");
        std::fs::write(&candidate, "sandbox: {}\n").unwrap();
        // Model replacement after the lstat-style discovery check and before
        // the checked open that supplies the candidate body.
        assert!(
            std::fs::symlink_metadata(&candidate)
                .unwrap()
                .file_type()
                .is_file()
        );
        let outside = dir.path().join("outside.toml");
        std::fs::write(&outside, "automations: true\n").unwrap();
        std::fs::remove_file(&candidate).unwrap();
        std::os::unix::fs::symlink(&outside, &candidate).unwrap();

        assert!(read_overlay_candidate(&candidate).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn discovery_open_rejects_candidate_replaced_with_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let candidate = dir.path().join(".thegn.toml");
        std::fs::write(&candidate, "sandbox: {}\n").unwrap();
        assert!(
            std::fs::symlink_metadata(&candidate)
                .unwrap()
                .file_type()
                .is_file()
        );
        std::fs::remove_file(&candidate).unwrap();
        nix::unistd::mkfifo(&candidate, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();

        assert!(read_overlay_candidate(&candidate).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn repo_automation_warnings_refuse_fifo_overlays_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        nix::unistd::mkfifo(
            &dir.path().join(".thegn.toml"),
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".thegn.yaml"),
            "automations:\n  enabled: true\n",
        )
        .unwrap();
        let root = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            assert!(
                tx.send(crate::config::Config::default().repo_automation_warnings(&root))
                    .is_ok()
            );
        });
        let warnings = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a FIFO .thegn.toml must not block automation detection");
        // A FIFO beside a regular overlay makes the overlay ambiguous
        // (THE-2824): neither is selected, and detection must not block.
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[cfg(unix)]
    #[test]
    fn repo_automation_warnings_refuse_symlink_overlays() {
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("elsewhere.toml");
        std::fs::write(&target, "[automations]\nenabled = true\n").unwrap();
        let linked = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&target, linked.path().join(".thegn.toml")).unwrap();
        assert!(
            crate::config::Config::default()
                .repo_automation_warnings(linked.path())
                .is_empty(),
            "a symlinked overlay is never selected, matching load_repo_overlay"
        );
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
            std::fs::write(
                &path,
                body.repeat(crate::config_budget::MAX_SOURCE_BYTES + 1),
            )
            .unwrap();
            let discovery = discover_repo_overlay(dir.path());
            assert!(discovery.selected().is_none(), "{extension}");
            assert!(discovery.unreadable_candidates().iter().any(|candidate| {
                candidate.path == path && candidate.error.contains("byte read limit")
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
        assert!(
            error.contains("limit") || error.contains("budget breached"),
            "{error}"
        );
    }

    #[test]
    fn lenient_env_selector_ignores_trailing_comments() {
        assert_eq!(
            lenient_env_selector("env = \"sprites\" # remote box\n", OverlayFormat::Toml),
            "sprites"
        );
        assert_eq!(
            lenient_env_selector("env = 'sprites'  # x\n", OverlayFormat::Toml),
            "sprites"
        );
        assert_eq!(
            lenient_env_selector("env: bigbox # remote\n", OverlayFormat::Yaml),
            "bigbox"
        );
    }

    #[test]
    fn lenient_env_selector_ignores_nested_env_keys() {
        // A TOML `env =` under a table header is not the top-level selector.
        assert_eq!(
            lenient_env_selector(
                "[hooks.post_create]\nenv = \"nested\"\n",
                OverlayFormat::Toml
            ),
            ""
        );
        // An indented YAML `env:` is nested too.
        assert_eq!(
            lenient_env_selector("sandbox:\n  env: nested\n", OverlayFormat::Yaml),
            ""
        );
        // The top-level selector is still found before any table.
        assert_eq!(
            lenient_env_selector(
                "env = \"sprites\"\n[sandbox]\nenv = \"other\"\n",
                OverlayFormat::Toml
            ),
            "sprites"
        );
    }

    #[test]
    fn lenient_env_selector_recovers_a_top_level_json_env() {
        for (body, expected) in [
            (r#"{"env":"sprites","sandbox":}"#, "sprites"),
            (
                "{\n  \"sandbox\": {\"env\": \"nested\"},\n  \"env\" : \"bigbox\",\n",
                "bigbox",
            ),
            // Nested members, array elements and string values are not the selector.
            (r#"{"sandbox":{"env":"nested"},"hooks":}"#, ""),
            (r#"[{"env":"nested"}"#, ""),
            (r#" ["env":"sprites"] "#, ""),
            (r#"{"devcontainer":"env","x":"y" "#, ""),
            (r#"{"devcontainer":"env": "sprites"}"#, ""),
            (r#"{"env":{"sprites":{}},"sandbox":}"#, ""),
            (r#"{"env":"unterminated"#, ""),
        ] {
            assert_eq!(
                lenient_env_selector(body, OverlayFormat::Json),
                expected,
                "{body:?}"
            );
        }
    }

    #[test]
    fn repo_overlay_parse_error_recovers_the_env_of_a_malformed_json_overlay() {
        // A malformed `.thegn.json` used to report an empty `selected_env`, so
        // the host never halted on the dropped non-local env selection.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".thegn.json"),
            r#"{"env": "sprites", "sandbox": }"#,
        )
        .unwrap();
        let error = repo_overlay_parse_error(dir.path()).expect("a malformed overlay");
        assert_eq!(error.selected_env, "sprites");
    }

    #[test]
    fn repo_overlay_parse_error_recovers_escaped_json_env_selectors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".thegn.json");
        for body in [
            r#"{"\u0065nv":"sprites","sandbox":}"#,
            r#"{"env":"spr\u0069tes","sandbox":}"#,
        ] {
            std::fs::write(&path, body).unwrap();
            let error = repo_overlay_parse_error(dir.path()).expect("a malformed overlay");
            assert_eq!(error.selected_env, "sprites", "{body:?}");
        }
    }

    #[test]
    fn repo_overlay_parse_error_keeps_a_schema_error_value_free() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".thegn.json"),
            r#"{"env":"sprites","sandbox":"SECRET_SENTINEL"}"#,
        )
        .unwrap();
        let error = repo_overlay_parse_error(dir.path()).expect("a schema-invalid overlay");
        assert_eq!(error.selected_env, "sprites");
        assert!(error.error.contains("schema error"), "{}", error.error);
        assert!(error.error.contains("line 1, column"), "{}", error.error);
        assert!(!error.error.contains("SECRET_SENTINEL"), "{}", error.error);
    }

    #[test]
    fn repo_overlay_parse_error_recovers_indented_yaml_and_triple_quoted_toml_env() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".thegn.yaml"),
            "  env: sprites\n  sandbox: [\n",
        )
        .unwrap();
        assert_eq!(
            repo_overlay_parse_error(dir.path()).unwrap().selected_env,
            "sprites"
        );

        // One format at a time: two candidates are refused as ambiguous.
        std::fs::remove_file(dir.path().join(".thegn.yaml")).unwrap();
        std::fs::write(
            dir.path().join(".thegn.toml"),
            "env = \"\"\"sprites\"\"\"\nsandbox = 1\n",
        )
        .unwrap();
        assert_eq!(
            repo_overlay_parse_error(dir.path()).unwrap().selected_env,
            "sprites"
        );
    }

    #[test]
    fn discovery_refuses_oversized_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".thegn.toml");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(crate::config_budget::MAX_SOURCE_BYTES as u64 + 1)
            .unwrap();
        drop(file);

        let discovery = discover_repo_overlay(dir.path());
        assert!(discovery.selected().is_none());
        assert_eq!(discovery.unreadable_candidates().len(), 1);
        assert_eq!(discovery.unreadable_candidates()[0].path, path);
        assert!(discovery.unreadable_candidates()[0].error.contains("limit"));
    }

    #[cfg(unix)]
    #[test]
    fn overlay_reader_refuses_a_symlink_after_the_metadata_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("outside.toml");
        std::fs::write(&target, "env = 'sprites'\n").unwrap();
        let link = dir.path().join(".thegn.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(read_overlay_candidate(&link).is_err());
    }

    #[test]
    fn parse_error_reports_a_size_rejected_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let oversized = dir.path().join(".thegn.toml");
        let file = std::fs::File::create(&oversized).unwrap();
        file.set_len(crate::config_budget::MAX_SOURCE_BYTES as u64 + 1)
            .unwrap();
        drop(file);

        let error = repo_overlay_parse_error(dir.path()).unwrap();
        assert_eq!(error.path, oversized);
        assert!(error.error.contains("limit"));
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

    #[test]
    fn repo_overlay_rule_priority_typos_are_reported() {
        let diagnostics = validate_repo_overlay(
            r#"[[notifications.rules]]
min_priority = "allert"
drop = true
[[notifications.rules]]
set_priority = "urgent"
"#,
            OverlayFormat::Toml,
        );
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.path == "notifications.rules[0].min_priority"
                    && diagnostic.message.contains("\"allert\"")
            }),
            "{diagnostics:?}"
        );
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.path == "notifications.rules[1].set_priority"
                    && diagnostic.message.contains("\"urgent\"")
            }),
            "{diagnostics:?}"
        );
    }
}
