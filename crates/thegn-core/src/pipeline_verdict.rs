//! Pure validation and policy for structured pipeline verdicts.
//!
//! The host owns dispatch, persistence, and transitions. This module defines
//! the bounded artifact contract those surfaces can share without duplicating
//! schema or severity policy.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Maximum encoded verdict size accepted from a worker.
pub const MAX_VERDICT_BYTES: usize = 256 * 1024;
/// Maximum findings in one verdict artifact.
pub const MAX_FINDINGS: usize = 200;
/// Maximum bytes in a finding's category, title, detail, or path.
pub const MAX_FINDING_FIELD_BYTES: usize = 4 * 1024;
/// Maximum bytes in an identifier such as a verdict or category.
pub const MAX_IDENTIFIER_BYTES: usize = 64;

/// `thegn.verdict/v1` artifact supplied by a pipeline worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerdictDocument {
    /// Versioned artifact discriminator.
    pub schema: String,
    /// One identifier declared by this step's `verdicts` list.
    pub verdict: String,
    /// Commit the worker reviewed.
    pub reviewed_commit: String,
    /// Bounded findings supporting the verdict.
    #[serde(default)]
    pub findings: Vec<VerdictFinding>,
}

/// One bounded finding in a verdict artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerdictFinding {
    /// Closed severity vocabulary.
    pub severity: FindingSeverity,
    /// Bounded identifier supplied by the worker.
    pub category: String,
    /// Concise finding title.
    pub title: String,
    /// Optional repository-relative path.
    #[serde(default)]
    pub path: Option<String>,
    /// Optional detail supporting the finding.
    pub detail: Option<String>,
}

/// Closed severity vocabulary used by findings and severity floors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FindingSeverity {
    /// Lowest severity level; a configured `low` floor includes this finding.
    Low,
    /// Informational or minor issue.
    Medium,
    /// Significant issue requiring attention.
    High,
    /// Critical issue requiring immediate action.
    Critical,
}

/// Why a verdict document was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerdictError {
    /// The encoded document exceeded the byte bound.
    TooLarge { bytes: usize },
    /// The JSON or document shape was malformed.
    Malformed(String),
    /// The schema discriminator was not supported.
    WrongSchema,
    /// The stated verdict was not declared by the step.
    UndeclaredVerdict,
    /// The document was reviewed against another commit.
    StaleCommit,
    /// The findings list exceeded the count bound.
    TooManyFindings { count: usize },
    /// A bounded text field was empty, too long, or contained controls.
    InvalidField(&'static str),
    /// A severity floor did not name one of the closed severity values.
    InvalidSeverityFloor,
}

impl fmt::Display for VerdictError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { bytes } => write!(
                f,
                "verdict is {bytes} bytes, maximum is {MAX_VERDICT_BYTES}"
            ),
            Self::Malformed(reason) => write!(f, "malformed verdict: {reason}"),
            Self::WrongSchema => f.write_str("verdict schema must be thegn.verdict/v1"),
            Self::UndeclaredVerdict => f.write_str("verdict is not declared by this step"),
            Self::StaleCommit => f.write_str("verdict reviewed commit does not match the lane tip"),
            Self::TooManyFindings { count } => {
                write!(f, "verdict has {count} findings, maximum is {MAX_FINDINGS}")
            }
            Self::InvalidField(field) => write!(
                f,
                "verdict field {field} is empty, too long, outside the repository, or contains terminal controls"
            ),
            Self::InvalidSeverityFloor => {
                f.write_str("invalid block_severity; expected low, medium, high, or critical")
            }
        }
    }
}

impl std::error::Error for VerdictError {}

/// Parse, validate, redact, and terminal-sanitize one verdict artifact.
///
/// The lane tip and step-declared verdict identifiers are authoritative inputs;
/// an absent or stale artifact must never be interpreted as approval.
pub fn validate(
    json: &str,
    declared_verdicts: &[String],
    lane_tip: &str,
) -> Result<VerdictDocument, VerdictError> {
    if json.len() > MAX_VERDICT_BYTES {
        return Err(VerdictError::TooLarge { bytes: json.len() });
    }
    let mut document: VerdictDocument = serde_json::from_str(json)
        .map_err(|_| VerdictError::Malformed("invalid JSON or verdict shape".to_owned()))?;
    if document.schema != "thegn.verdict/v1" {
        return Err(VerdictError::WrongSchema);
    }
    validate_identifier("verdict", &document.verdict)?;
    if !declared_verdicts
        .iter()
        .any(|declared| declared == &document.verdict)
    {
        return Err(VerdictError::UndeclaredVerdict);
    }
    validate_raw_text("reviewed_commit", &document.reviewed_commit)?;
    if document.reviewed_commit != lane_tip {
        return Err(VerdictError::StaleCommit);
    }
    if document.findings.len() > MAX_FINDINGS {
        return Err(VerdictError::TooManyFindings {
            count: document.findings.len(),
        });
    }
    for finding in &mut document.findings {
        finding.category = sanitize_identifier("finding.category", &finding.category)?;
        finding.title = sanitize_text("finding.title", &finding.title)?;
        if let Some(path) = &mut finding.path {
            *path = sanitize_text("finding.path", path)?;
            if !is_repository_relative(path) {
                return Err(VerdictError::InvalidField("finding.path"));
            }
        }
        if let Some(detail) = &mut finding.detail {
            *detail = sanitize_text("finding.detail", detail)?;
        }
    }
    Ok(document)
}

/// Apply a step's optional severity floor to a validated verdict.
///
/// When any finding reaches the configured floor, the configured blocking
/// verdict is returned. With no floor, the worker's declared verdict is kept.
pub fn effective_verdict<'a>(
    document: &'a VerdictDocument,
    declared_verdicts: &[String],
    block_severity: Option<&str>,
    block_verdict: Option<&'a str>,
) -> Result<&'a str, VerdictError> {
    let Some(floor) = block_severity else {
        return Ok(&document.verdict);
    };
    let floor = parse_severity(floor).ok_or(VerdictError::InvalidSeverityFloor)?;
    if document
        .findings
        .iter()
        .any(|finding| finding.severity >= floor)
    {
        let blocking = block_verdict.unwrap_or("block");
        if !declared_verdicts.iter().any(|value| value == blocking) {
            return Err(VerdictError::InvalidField("block_verdict"));
        }
        // Ranks only order the conventional vocabulary. A step-specific
        // blocking verdict (rank 0) is authoritative: comparing against it
        // would let a stated `approve` outrank it and survive the floor.
        let stated_rank = conventional_verdict_rank(&document.verdict);
        let blocking_rank = conventional_verdict_rank(blocking);
        if document.verdict == "block" || (blocking_rank != 0 && stated_rank > blocking_rank) {
            return Ok(&document.verdict);
        }
        return Ok(blocking);
    }
    Ok(&document.verdict)
}

fn conventional_verdict_rank(verdict: &str) -> u8 {
    match verdict {
        "approve" => 1,
        "request_changes" => 2,
        "block" => 3,
        _ => 0,
    }
}

fn parse_severity(value: &str) -> Option<FindingSeverity> {
    match value {
        "low" => Some(FindingSeverity::Low),
        "medium" => Some(FindingSeverity::Medium),
        "high" => Some(FindingSeverity::High),
        "critical" => Some(FindingSeverity::Critical),
        _ => None,
    }
}

fn validate_identifier(field: &'static str, value: &str) -> Result<(), VerdictError> {
    if value.is_empty()
        || value.len() > MAX_IDENTIFIER_BYTES
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(VerdictError::InvalidField(field));
    }
    Ok(())
}

fn validate_raw_text(field: &'static str, value: &str) -> Result<(), VerdictError> {
    if value.trim().is_empty()
        || value.len() > MAX_FINDING_FIELD_BYTES
        || value.chars().any(char::is_control)
    {
        return Err(VerdictError::InvalidField(field));
    }
    Ok(())
}

fn sanitize_text(field: &'static str, value: &str) -> Result<String, VerdictError> {
    let redacted = crate::ci_log::redact(value);
    let sanitized = crate::terminal_text::display_text(&redacted).into_owned();
    if sanitized.trim().is_empty()
        || sanitized.len() > MAX_FINDING_FIELD_BYTES
        || sanitized.chars().any(|character| character.is_control())
    {
        return Err(VerdictError::InvalidField(field));
    }
    Ok(sanitized)
}

/// Whether a worker-supplied finding path is lexically repository-relative:
/// not absolute (POSIX, UNC or drive-qualified) and with no `..` component.
/// The contract documents the field as repository-relative, and a consumer
/// that joins it onto the worktree must not be steered outside it by a lexical
/// traversal. This is not filesystem containment: a symlink inside the worktree
/// can still resolve outside the checkout, so consumers that read files must
/// enforce their own canonical path check.
fn is_repository_relative(path: &str) -> bool {
    let bytes = path.as_bytes();
    let drive_qualified = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    !(path.starts_with('/') || path.starts_with('\\') || drive_qualified)
        && path
            .split(['/', '\\'])
            .all(|component| component.trim() != "..")
}

fn sanitize_identifier(field: &'static str, value: &str) -> Result<String, VerdictError> {
    if crate::ci_log::contains_known_credential(value).is_some() {
        return Err(VerdictError::InvalidField(field));
    }
    validate_identifier(field, value)?;
    if value.len() > MAX_FINDING_FIELD_BYTES {
        return Err(VerdictError::InvalidField(field));
    }
    Ok(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIP: &str = "0123456789abcdef0123456789abcdef01234567";

    fn declared() -> Vec<String> {
        vec![
            "approve".into(),
            "request_changes".into(),
            "block".into(),
            "pass".into(),
        ]
    }

    fn artifact(verdict: &str, findings: &str) -> String {
        format!(
            r#"{{"schema":"thegn.verdict/v1","verdict":"{verdict}","reviewed_commit":"{TIP}","findings":{findings}}}"#
        )
    }

    #[test]
    fn accepts_declared_verdict_and_current_commit() {
        let parsed = validate(&artifact("pass", "[]"), &declared(), TIP).expect("valid verdict");
        assert_eq!(parsed.verdict, "pass");
        assert_eq!(parsed.reviewed_commit, TIP);
    }

    #[test]
    fn rejects_invalid_schema_verdict_commit_and_finding_fields() {
        let bad_schema = artifact("approve", "[]").replace("thegn.verdict/v1", "thegn.verdict/v2");
        assert_eq!(
            validate(&bad_schema, &declared(), TIP),
            Err(VerdictError::WrongSchema)
        );
        assert!(matches!(
            validate(&artifact("unknown", "[]"), &declared(), TIP),
            Err(VerdictError::UndeclaredVerdict)
        ));
        assert!(matches!(
            validate(
                &artifact("approve", "[]"),
                &declared(),
                "fedcba9876543210fedcba9876543210fedcba98"
            ),
            Err(VerdictError::StaleCommit)
        ));
        let invalid_finding = artifact(
            "approve",
            r#"[{"severity":"urgent","category":"security","title":"bad"}]"#,
        );
        assert!(matches!(
            validate(&invalid_finding, &declared(), TIP),
            Err(VerdictError::Malformed(_))
        ));
        let invalid_category = artifact(
            "approve",
            r#"[{"severity":"high","category":"bad category","title":"bad"}]"#,
        );
        assert_eq!(
            validate(&invalid_category, &declared(), TIP),
            Err(VerdictError::InvalidField("finding.category"))
        );
    }

    #[test]
    fn rejects_oversized_documents_and_more_than_two_hundred_findings() {
        assert!(matches!(
            validate(&" ".repeat(MAX_VERDICT_BYTES + 1), &declared(), TIP),
            Err(VerdictError::TooLarge { .. })
        ));
        let finding = r#"{"severity":"low","category":"test","title":"finding"}"#;
        let findings = format!("[{}]", vec![finding; MAX_FINDINGS + 1].join(","));
        assert!(matches!(
            validate(&artifact("approve", &findings), &declared(), TIP),
            Err(VerdictError::TooManyFindings { count }) if count == MAX_FINDINGS + 1
        ));
    }

    #[test]
    fn severity_floor_overrides_approve_and_rejects_unknown_floor() {
        let parsed = validate(
            &artifact("approve", r#"[{"severity":"high","category":"auth","title":"unsafe","detail":"token=secret"}]"#),
            &declared(),
            TIP,
        )
        .expect("valid verdict");
        assert_eq!(
            effective_verdict(&parsed, &declared(), Some("high"), None),
            Ok("block")
        );
        assert_eq!(
            effective_verdict(&parsed, &declared(), Some("critical"), None),
            Ok("approve")
        );
        assert!(matches!(
            effective_verdict(&parsed, &declared(), Some("urgent"), None),
            Err(VerdictError::InvalidSeverityFloor)
        ));
        assert!(
            !parsed.findings[0]
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("secret")
        );
    }

    #[test]
    fn errors_do_not_echo_worker_values_or_terminal_controls() {
        let credential = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let malformed = format!(
            r#"{{"schema":"thegn.verdict/v1","verdict":"approve","reviewed_commit":"{TIP}","{credential}\u001b":"x"}}"#
        );
        let error = validate(&malformed, &declared(), TIP)
            .unwrap_err()
            .to_string();
        assert!(!error.contains(credential));
        assert!(!error.contains('\u{1b}'));

        let stale = format!(
            r#"{{"schema":"thegn.verdict/v1","verdict":"approve","reviewed_commit":"{credential}\u001b","findings":[]}}"#
        );
        let error = validate(&stale, &declared(), TIP).unwrap_err().to_string();
        assert!(!error.contains(credential));
        assert!(!error.contains('\u{1b}'));
    }

    #[test]
    fn rejects_bad_json_identifiers_and_finding_text() {
        assert!(matches!(
            validate("{", &declared(), TIP),
            Err(VerdictError::Malformed(_))
        ));
        assert_eq!(
            validate(&artifact("bad verdict", "[]"), &declared(), TIP),
            Err(VerdictError::InvalidField("verdict"))
        );
        for field in ["title", "path", "detail"] {
            let finding =
                match field {
                    "title" => r#"[{"severity":"low","category":"test","title":""}]"#.to_owned(),
                    "path" => r#"[{"severity":"low","category":"test","title":"ok","path":""}]"#
                        .to_owned(),
                    _ => r#"[{"severity":"low","category":"test","title":"ok","detail":""}]"#
                        .to_owned(),
                };
            assert!(matches!(
                validate(&artifact("approve", &finding), &declared(), TIP),
                Err(VerdictError::InvalidField(_))
            ));
        }
    }

    #[test]
    fn redacts_credential_paths_and_rejects_credential_categories() {
        let credential = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let path_finding = format!(
            r#"[{{"severity":"high","category":"security","title":"issue","path":"src/{credential}.rs"}}]"#
        );
        let parsed = validate(&artifact("approve", &path_finding), &declared(), TIP)
            .expect("path credential is redacted");
        assert!(
            !parsed.findings[0]
                .path
                .as_deref()
                .unwrap()
                .contains(credential)
        );

        let category_finding =
            format!(r#"[{{"severity":"high","category":"{credential}","title":"issue"}}]"#);
        let error = validate(&artifact("approve", &category_finding), &declared(), TIP)
            .unwrap_err()
            .to_string();
        assert!(!error.contains(credential));
    }

    #[test]
    fn rejects_finding_paths_outside_the_repository() {
        for path in [
            "/etc/passwd",
            "../../home/user/.ssh/id_ed25519",
            "src/../../outside.rs",
            "src\\..\\..\\outside.rs",
            "\\\\server\\share\\file",
            "C:\\Windows\\win.ini",
            "..",
        ] {
            let finding = serde_json::json!([{
                "severity": "low",
                "category": "test",
                "title": "escape",
                "path": path,
            }])
            .to_string();
            assert_eq!(
                validate(&artifact("approve", &finding), &declared(), TIP),
                Err(VerdictError::InvalidField("finding.path")),
                "{path:?} must be refused"
            );
        }
        for path in ["src/retry.rs", "docs/a..b.md", ".github/workflows/ci.yml"] {
            let finding = serde_json::json!([{
                "severity": "low",
                "category": "test",
                "title": "inside",
                "path": path,
            }])
            .to_string();
            let parsed = validate(&artifact("approve", &finding), &declared(), TIP)
                .unwrap_or_else(|e| panic!("{path:?} is repository-relative: {e}"));
            assert_eq!(parsed.findings[0].path.as_deref(), Some(path));
        }
    }

    #[test]
    fn rejects_fields_that_exceed_the_bound_after_terminal_sanitization() {
        let expanded = format!("{}\u{0001}", "x".repeat(MAX_FINDING_FIELD_BYTES - 1));
        let finding = serde_json::json!([{
            "severity": "low",
            "category": "test",
            "title": "bounded",
            "path": expanded,
        }])
        .to_string();
        assert_eq!(
            validate(&artifact("approve", &finding), &declared(), TIP),
            Err(VerdictError::InvalidField("finding.path"))
        );
    }

    #[test]
    fn severity_floor_requires_a_declared_block_verdict_and_preserves_block() {
        let parsed = validate(
            &artifact(
                "block",
                r#"[{"severity":"critical","category":"security","title":"issue"}]"#,
            ),
            &declared(),
            TIP,
        )
        .expect("valid blocking verdict");
        assert_eq!(
            effective_verdict(
                &parsed,
                &declared(),
                Some("critical"),
                Some("request_changes")
            ),
            Ok("block")
        );
        assert_eq!(
            effective_verdict(&parsed, &declared(), Some("critical"), Some("missing")),
            Err(VerdictError::InvalidField("block_verdict"))
        );
        assert_eq!(
            effective_verdict(&parsed, &declared(), None, None),
            Ok("block")
        );

        let custom_verdicts = vec![
            "pass".to_owned(),
            "fail".to_owned(),
            "needs_human".to_owned(),
        ];
        let custom = validate(
            &artifact(
                "pass",
                r#"[{"severity":"high","category":"security","title":"issue"}]"#,
            ),
            &custom_verdicts,
            TIP,
        )
        .expect("custom verdict set");
        assert_eq!(
            effective_verdict(&custom, &custom_verdicts, Some("high"), Some("fail")),
            Ok("fail")
        );
    }

    #[test]
    fn severity_floor_overrides_approve_with_a_step_specific_block_verdict() {
        // A step mixing `approve` with its own blocking word: `approve` ranks
        // above any unconventional verdict, so it used to survive the floor.
        let verdicts = vec!["approve".to_owned(), "needs_human".to_owned()];
        let parsed = validate(
            &artifact(
                "approve",
                r#"[{"severity":"critical","category":"security","title":"issue"}]"#,
            ),
            &verdicts,
            TIP,
        )
        .expect("valid verdict");
        assert_eq!(
            effective_verdict(&parsed, &verdicts, Some("high"), Some("needs_human")),
            Ok("needs_human")
        );
    }

    #[test]
    fn severity_floor_preserves_explicit_block_with_a_step_specific_verdict() {
        let verdicts = vec![
            "approve".to_owned(),
            "block".to_owned(),
            "needs_human".to_owned(),
        ];
        let parsed = validate(
            &artifact(
                "block",
                r#"[{"severity":"critical","category":"security","title":"issue"}]"#,
            ),
            &verdicts,
            TIP,
        )
        .expect("valid verdict");
        assert_eq!(
            effective_verdict(&parsed, &verdicts, Some("high"), Some("needs_human")),
            Ok("block")
        );
    }
}
