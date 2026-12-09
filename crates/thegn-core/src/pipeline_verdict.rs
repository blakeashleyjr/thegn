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
    /// No severity floor is crossed by this finding.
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
    UndeclaredVerdict(String),
    /// The document was reviewed against another commit.
    StaleCommit { reviewed: String, lane_tip: String },
    /// The findings list exceeded the count bound.
    TooManyFindings { count: usize },
    /// A bounded text field was empty, too long, or contained controls.
    InvalidField(&'static str),
    /// A severity floor did not name one of the closed severity values.
    InvalidSeverityFloor(String),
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
            Self::UndeclaredVerdict(verdict) => {
                write!(f, "verdict {verdict:?} is not declared by this step")
            }
            Self::StaleCommit { reviewed, lane_tip } => write!(
                f,
                "verdict reviewed commit {reviewed:?}, lane tip is {lane_tip:?}"
            ),
            Self::TooManyFindings { count } => {
                write!(f, "verdict has {count} findings, maximum is {MAX_FINDINGS}")
            }
            Self::InvalidField(field) => write!(
                f,
                "verdict field {field} is empty, too long, or contains terminal controls"
            ),
            Self::InvalidSeverityFloor(value) => write!(
                f,
                "invalid block_severity {value:?}; expected low, medium, high, or critical"
            ),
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
    let mut document: VerdictDocument =
        serde_json::from_str(json).map_err(|error| VerdictError::Malformed(error.to_string()))?;
    if document.schema != "thegn.verdict/v1" {
        return Err(VerdictError::WrongSchema);
    }
    validate_identifier("verdict", &document.verdict)?;
    if !declared_verdicts
        .iter()
        .any(|declared| declared == &document.verdict)
    {
        return Err(VerdictError::UndeclaredVerdict(document.verdict));
    }
    validate_text(
        "reviewed_commit",
        &document.reviewed_commit,
        MAX_FINDING_FIELD_BYTES,
    )?;
    if document.reviewed_commit != lane_tip {
        return Err(VerdictError::StaleCommit {
            reviewed: document.reviewed_commit,
            lane_tip: lane_tip.to_owned(),
        });
    }
    if document.findings.len() > MAX_FINDINGS {
        return Err(VerdictError::TooManyFindings {
            count: document.findings.len(),
        });
    }
    for finding in &mut document.findings {
        validate_identifier("finding.category", &finding.category)?;
        validate_text("finding.title", &finding.title, MAX_FINDING_FIELD_BYTES)?;
        if let Some(path) = &mut finding.path {
            validate_text("finding.path", path, MAX_FINDING_FIELD_BYTES)?;
            *path = crate::terminal_text::display_text(path).into_owned();
        }
        if let Some(detail) = &mut finding.detail {
            validate_text("finding.detail", detail, MAX_FINDING_FIELD_BYTES)?;
            let redacted = crate::ci_log::redact(detail);
            *detail = crate::terminal_text::display_text(&redacted).into_owned();
        }
        let title = crate::ci_log::redact(&finding.title);
        finding.title = crate::terminal_text::display_text(&title).into_owned();
    }
    Ok(document)
}

/// Apply a step's optional severity floor to a validated verdict.
///
/// When any finding reaches the configured floor, the configured blocking
/// verdict is returned. With no floor, the worker's declared verdict is kept.
pub fn effective_verdict<'a>(
    document: &'a VerdictDocument,
    block_severity: Option<&str>,
    block_verdict: Option<&'a str>,
) -> Result<&'a str, VerdictError> {
    let Some(floor) = block_severity else {
        return Ok(&document.verdict);
    };
    let floor = parse_severity(floor)
        .ok_or_else(|| VerdictError::InvalidSeverityFloor(floor.to_owned()))?;
    if document
        .findings
        .iter()
        .any(|finding| finding.severity >= floor)
    {
        return Ok(block_verdict.unwrap_or("block"));
    }
    Ok(&document.verdict)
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

fn validate_text(field: &'static str, value: &str, max_bytes: usize) -> Result<(), VerdictError> {
    if value.trim().is_empty()
        || value.len() > max_bytes
        || value.chars().any(|character| character.is_control())
    {
        return Err(VerdictError::InvalidField(field));
    }
    Ok(())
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
            Err(VerdictError::UndeclaredVerdict(_))
        ));
        assert!(matches!(
            validate(
                &artifact("approve", "[]"),
                &declared(),
                "fedcba9876543210fedcba9876543210fedcba98"
            ),
            Err(VerdictError::StaleCommit { .. })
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
            Err(VerdictError::TooManyFindings { count: MAX_FINDINGS + 1 })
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
        assert_eq!(effective_verdict(&parsed, Some("high"), None), Ok("block"));
        assert_eq!(
            effective_verdict(&parsed, Some("critical"), None),
            Ok("approve")
        );
        assert!(matches!(
            effective_verdict(&parsed, Some("urgent"), None),
            Err(VerdictError::InvalidSeverityFloor(_))
        ));
        assert!(
            !parsed.findings[0]
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("secret")
        );
    }
}
