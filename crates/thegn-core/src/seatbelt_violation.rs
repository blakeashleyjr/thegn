//! Bounded parsing for tagged Seatbelt denial events from `log stream --style ndjson`.
//!
//! The parser accepts only caller-known pane tags and keeps the process, pid,
//! denied operation, and target needed to explain a violation.

use std::fmt;

/// Maximum encoded unified-log record accepted by the parser.
pub const MAX_SEATBELT_LOG_LINE_BYTES: usize = 16 * 1024;
const MAX_FIELD_BYTES: usize = 4 * 1024;

/// A per-daemon identifier persisted by the pane daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DaemonRunId([u8; 8]);

impl DaemonRunId {
    /// Create an identifier from eight random bytes.
    pub const fn new(bytes: [u8; 8]) -> Self {
        Self(bytes)
    }

    fn hex(self) -> String {
        hex(&self.0)
    }
}

/// A tag that identifies one pane within one daemon run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RunTag(String);

impl RunTag {
    /// Construct the stable `thegn:<pane nonce>~<daemon run id>` tag.
    pub fn new(pane_nonce: [u8; 8], daemon_run_id: DaemonRunId) -> Self {
        let pane_nonce = hex(&pane_nonce);
        Self(format!("thegn:{pane_nonce}~{}", daemon_run_id.hex()))
    }

    /// Parse a tag with exactly sixteen lowercase hex digits in each component.
    pub fn parse(value: &str) -> Option<Self> {
        let (pane, daemon) = value.strip_prefix("thegn:")?.split_once('~')?;
        if !valid_nonce(pane) || !valid_nonce(daemon) {
            return None;
        }
        Some(Self(value.to_owned()))
    }

    /// Return the tag spelling used in SBPL and unified-log messages.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RunTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn valid_nonce(value: &str) -> bool {
    value.len() == 16
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut value = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        value.push(char::from(DIGITS[usize::from(*byte >> 4)]));
        value.push(char::from(DIGITS[usize::from(*byte & 0x0f)]));
    }
    value
}

/// The useful, bounded fields from one tagged Seatbelt denial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatbeltViolation {
    /// Recognized pane and daemon tag.
    pub tag: RunTag,
    /// Process name reported in the denial message.
    pub process: String,
    /// Process identifier reported in the denial message.
    pub pid: u32,
    /// Denied Seatbelt operation.
    pub operation: String,
    /// Optional denied path or resource.
    pub target: Option<String>,
}

/// Parse one unified-log NDJSON record, routing it only when its suffix tag is known.
///
/// Malformed, oversized, non-denial, and unknown-tag records are ignored.
pub fn parse_line(line: &str, known_tags: &[RunTag]) -> Option<SeatbeltViolation> {
    if line.len() > MAX_SEATBELT_LOG_LINE_BYTES {
        return None;
    }
    let record: serde_json::Value = serde_json::from_str(line).ok()?;
    let message = record.get("eventMessage")?.as_str()?;

    let (tagged_message, tag) = known_tags.iter().find_map(|tag| {
        let prefix = message.strip_suffix(tag.as_str())?;
        prefix.strip_suffix(' ').map(|message| (message, tag))
    })?;

    let denial = tagged_message.strip_prefix("Sandbox:")?.trim_start();
    let (process_with_pid, rest) = denial.rsplit_once(") deny(")?;
    let (process, pid) = process_with_pid.rsplit_once('(')?;
    let process = process.trim();
    let pid = pid.parse::<u32>().ok()?;
    let (count, rest) = rest.split_once(')')?;
    if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let rest = rest.strip_prefix(' ')?;
    let (operation, target) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, None), |(operation, target)| {
            (operation, Some(target))
        });

    if process.is_empty()
        || operation.is_empty()
        || !bounded_field(process)
        || !bounded_field(operation)
        || target.is_some_and(|target| target.is_empty() || !bounded_field(target))
    {
        return None;
    }

    Some(SeatbeltViolation {
        tag: tag.clone(),
        process: process.to_owned(),
        pid,
        operation: operation.to_owned(),
        target: target.map(str::to_owned),
    })
}

fn bounded_field(value: &str) -> bool {
    value.len() <= MAX_FIELD_BYTES && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::{DaemonRunId, MAX_SEATBELT_LOG_LINE_BYTES, RunTag, SeatbeltViolation, parse_line};

    fn tag() -> RunTag {
        RunTag::new([0x01; 8], DaemonRunId::new([0xa2; 8]))
    }

    fn known() -> [RunTag; 1] {
        [tag()]
    }

    #[test]
    fn ndjson_file_denial_golden() {
        let tags = known();
        let line = concat!(
            r#"{"timestamp":"2026-12-12 10:15:30.000000+0100","eventMessage":""#,
            "Sandbox: git(4242) deny(1) file-write-create /worktree/src/main.rs ",
            "thegn:0101010101010101~a2a2a2a2a2a2a2a2",
            r#"","processID":4242,"process":"git"}"#,
        );
        assert_eq!(
            parse_line(line, &tags),
            Some(SeatbeltViolation {
                tag: tag(),
                process: "git".to_owned(),
                pid: 4242,
                operation: "file-write-create".to_owned(),
                target: Some("/worktree/src/main.rs".to_owned()),
            })
        );
    }

    #[test]
    fn ndjson_denial_without_target_golden() {
        let tags = known();
        let line = concat!(
            r#"{"eventMessage":"Sandbox: shell(81) deny(1) process-fork "#,
            "thegn:0101010101010101~a2a2a2a2a2a2a2a2",
            r#""}"#,
        );
        let parsed = parse_line(line, &tags).unwrap();
        assert_eq!(parsed.operation, "process-fork");
        assert_eq!(parsed.target, None);
    }

    #[test]
    fn malformed_records_are_ignored() {
        let tags = known();
        for line in [
            "not json",
            r#"{"eventMessage":7}"#,
            concat!(
                r#"{"eventMessage":"Sandbox: shell(abc) deny(1) file-read-data /tmp "#,
                "thegn:0101010101010101~a2a2a2a2a2a2a2a2",
                r#""}"#,
            ),
            concat!(
                r#"{"eventMessage":"Sandbox: shell(81) allow file-read-data /tmp "#,
                "thegn:0101010101010101~a2a2a2a2a2a2a2a2",
                r#""}"#,
            ),
        ] {
            assert_eq!(parse_line(line, &tags), None, "{line}");
        }
    }

    #[test]
    fn record_size_limit_accepts_valid_denials_and_rejects_one_byte_over() {
        let tags = known();
        let message = concat!(
            "Sandbox: git(4242) deny(1) file-write-create /worktree/src/main.rs ",
            "thegn:0101010101010101~a2a2a2a2a2a2a2a2"
        );
        let prefix = format!("{{\"eventMessage\":\"{message}\",\"ignored\":\"");
        let suffix = "\"}";
        let padding = MAX_SEATBELT_LOG_LINE_BYTES - prefix.len() - suffix.len();
        let at_limit = format!("{prefix}{}{suffix}", "x".repeat(padding));
        assert_eq!(at_limit.len(), MAX_SEATBELT_LOG_LINE_BYTES);
        assert!(parse_line(&at_limit, &tags).is_some());

        let one_over = format!("{prefix}{}{suffix}", "x".repeat(padding + 1));
        assert_eq!(one_over.len(), MAX_SEATBELT_LOG_LINE_BYTES + 1);
        assert_eq!(parse_line(&one_over, &tags), None);
    }

    #[test]
    fn denial_header_requires_numeric_count_and_separator() {
        let tags = known();
        for malformed in [
            "deny() file-read-data",
            "deny(garbage) file-read-data",
            "deny(1)file-read-data",
        ] {
            let line = format!(
                "{{\"eventMessage\":\"Sandbox: shell(81) {malformed} /tmp {tag}\"}}",
                tag = tag().as_str()
            );
            assert_eq!(parse_line(&line, &tags), None, "{malformed}");
        }
    }

    #[test]
    fn process_name_may_contain_parentheses_before_pid() {
        let tags = known();
        let line = format!(
            "{{\"eventMessage\":\"Sandbox: helper(debug)(81) deny(1) file-read-data /tmp {tag}\"}}",
            tag = tag().as_str()
        );
        let parsed = parse_line(&line, &tags).unwrap();
        assert_eq!(parsed.process, "helper(debug)");
        assert_eq!(parsed.pid, 81);
    }

    #[test]
    fn target_preserves_trailing_space_before_tag_delimiter() {
        let tags = known();
        let line = format!(
            "{{\"eventMessage\":\"Sandbox: shell(81) deny(1) file-read-data /tmp/name  {tag}\"}}",
            tag = tag().as_str()
        );
        let parsed = parse_line(&line, &tags).unwrap();
        assert_eq!(parsed.target.as_deref(), Some("/tmp/name "));
    }

    #[test]
    fn unknown_tag_lines_ignored() {
        let tags = [RunTag::new([0x02; 8], DaemonRunId::new([0xa2; 8]))];
        let line = concat!(
            r#"{"eventMessage":"Sandbox: git(4242) deny(1) file-write-create "#,
            "/worktree/src/main.rs thegn:0101010101010101~a2a2a2a2a2a2a2a2",
            r#""}"#,
        );
        assert_eq!(parse_line(line, &tags), None);
    }

    #[test]
    fn tag_parser_requires_the_fixed_lowercase_hex_shape() {
        assert!(RunTag::parse("thegn:0101010101010101~a2a2a2a2a2a2a2a2").is_some());
        assert!(RunTag::parse("thegn:0101010101010101~A2A2A2A2A2A2A2A2").is_none());
        assert!(RunTag::parse("thegn:short~a2a2a2a2a2a2a2a2").is_none());
    }
}
