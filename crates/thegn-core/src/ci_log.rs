//! Bounded, redacted CI-log data shared by every read path.
//!
//! Provider output is untrusted text.  This module is deliberately pure so a
//! provider, cache, prompt, terminal, CLI, or control surface can all apply
//! the same bounds and redaction rules before exposing it.

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeSet, VecDeque};

/// The marker used for every value removed from a CI log.
pub const REDACTION_MARKER: &str = "***redacted***";
/// An absolute storage ceiling. Configured limits may be lower, never higher.
pub const HARD_MAX_LOG_BYTES: usize = 4 * 1024 * 1024;
/// An absolute line ceiling used by the cache as a last-resort guard.
pub const HARD_MAX_LOG_LINES: usize = 100_000;
/// Version of the redaction rules applied to an entry's text. 0 = never
/// redacted (or unknown), 1 = every cached row written before versioning (the
/// integer `redacted` column held 1), 2 = rules before unterminated quoted
/// values were masked, 3 = rules before escaped quote delimiters, successive
/// quoted assignments, and URL passwords for non-HTTP schemes were handled,
/// 4 = the current `redact` rules. Bump it whenever `redact`/`redact_stream_line`
/// learn a new secret shape, so cached rows are re-redacted on their next read.
pub const REDACTION_POLICY_VERSION: u32 = 4;

/// Sanitize CI log text through the shared terminal text policy while
/// preserving line formatting.
pub fn inert_controls(input: &str) -> Cow<'_, str> {
    crate::terminal_text::log_text(input)
}

/// A redacted, bounded log entry suitable for persistence or transport.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiLogEntry {
    pub worktree: String,
    pub run_id: String,
    pub job_id: String,
    pub job_name: String,
    pub text: String,
    #[serde(default)]
    pub truncated: bool,
    /// True when a redaction pass was applied; this does not prove that every
    /// possible secret shape was recognized.
    #[serde(default)]
    pub redacted: bool,
    /// Redaction policy version applied to this entry; 0 for older producers.
    #[serde(default)]
    pub policy_version: u32,
    pub fetched_at: i64,
    #[serde(default)]
    pub head_sha: String,
    /// Provider context that produced the log (`<system>:<host>/<project>`);
    /// empty when unknown or written before schema v99.
    #[serde(default)]
    pub context: String,
    /// Provider run attempt the log was captured for; None when unknown or the provider has no attempts.
    #[serde(default)]
    pub attempt: Option<u64>,
    /// Some(true) when redactor output is present in the text, Some(false) when the redactor found
    /// nothing to change in what it saw, None for rows written before schema v103; metadata only,
    /// not proof that every secret shape was recognised.
    #[serde(default)]
    pub redaction_changed: Option<bool>,
}

/// The identity used to deduplicate an autofix handoff.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CiLogCandidate {
    pub worktree: String,
    pub run_id: String,
    pub job_id: String,
    pub head_sha: String,
    #[serde(default)]
    pub context: String,
    /// Provider run attempt the claim belongs to; None when unknown or the provider has no attempts.
    #[serde(default)]
    pub attempt: Option<u64>,
}

impl CiLogEntry {
    /// Construct an entry while enforcing the public log contract.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        worktree: impl Into<String>,
        run_id: impl Into<String>,
        job_id: impl Into<String>,
        job_name: impl Into<String>,
        text: &str,
        max_lines: usize,
        max_bytes: usize,
        fetched_at: i64,
    ) -> Self {
        let redacted_text = redact(text);
        let (bounded, truncated) = bounded_window(&redacted_text, max_lines, max_bytes);
        let changed = redacted_text != text || text.contains(REDACTION_MARKER);
        Self {
            worktree: worktree.into(),
            run_id: run_id.into(),
            job_id: job_id.into(),
            job_name: job_name.into(),
            text: bounded,
            truncated,
            redacted: true,
            policy_version: REDACTION_POLICY_VERSION,
            fetched_at,
            head_sha: String::new(),
            context: String::new(),
            attempt: None,
            redaction_changed: Some(changed),
        }
    }

    /// Reapply current redaction and hard bounds to an entry from an older
    /// policy. Entries produced by a newer policy are preserved unchanged.
    #[must_use]
    pub fn revalidated(mut self) -> Self {
        if self.policy_version < REDACTION_POLICY_VERSION {
            let redacted = redact(&self.text);
            if redacted != self.text {
                self.redaction_changed = Some(true);
            }
            let (text, truncated) = bounded_tail(&redacted, HARD_MAX_LOG_LINES, HARD_MAX_LOG_BYTES);
            self.text = text;
            self.truncated |= truncated;
            self.redacted = true;
            self.policy_version = REDACTION_POLICY_VERSION;
        }
        self
    }

    pub fn candidate(&self) -> CiLogCandidate {
        CiLogCandidate {
            worktree: self.worktree.clone(),
            run_id: self.run_id.clone(),
            job_id: self.job_id.clone(),
            head_sha: self.head_sha.clone(),
            context: self.context.clone(),
            attempt: self.attempt,
        }
    }
}

/// Keep the newest complete UTF-8 lines under both limits.
///
/// A zero limit means keep nothing; it never means unlimited. Lines are kept
/// as complete newline-delimited chunks, so a multi-byte character is never
/// split and the returned text is always valid UTF-8.
pub fn bounded_tail(text: &str, max_lines: usize, max_bytes: usize) -> (String, bool) {
    if text.is_empty() {
        return (String::new(), false);
    }
    if max_lines == 0 || max_bytes == 0 {
        return (String::new(), true);
    }

    // Walk the newline-inclusive chunks backward so a short tail never
    // allocates a slice for every earlier line in a long log.
    let mut end = text.len();
    let mut kept = 0;
    let mut bytes = 0;
    while kept < max_lines && end > 0 {
        let search_end = if text.as_bytes()[end - 1] == b'\n' {
            end - 1
        } else {
            end
        };
        let start = text[..search_end]
            .rfind('\n')
            .map_or(0, |newline| newline + 1);
        let chunk = &text[start..end];
        if bytes + chunk.len() > max_bytes {
            break;
        }
        bytes += chunk.len();
        kept += 1;
        end = start;
    }
    let truncated = end > 0;
    (text[end..].to_owned(), truncated)
}

static URL_USERINFO: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)(https?://)[^\s/@:?#]+(?::[^\s/@?#]*)?@").unwrap());
/// `scheme://[user]:password@` for any URL scheme (database, cache and broker
/// URLs carry credentials the same way), including an empty user name.
static URL_PASSWORD: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)(\b[a-z][a-z0-9+.-]*://)[^\s/@:?#]*:[^\s/@?#]+@").unwrap());
static AUTH_HEADER: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(\b(?:authorization|proxy-authorization)[^\S\r\n]*:[^\S\r\n]*)[^\s]+(?:[^\S\r\n]+[^\s]+)?",
    )
    .unwrap()
});
static BEARER: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)(\bbearer[^\S\r\n]+)[^\s]+").unwrap());
static DOUBLE_QUOTED_ASSIGNMENT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?imR)(\b(?:[A-Za-z_][A-Za-z0-9_-]*(?:token|password|passwd|secret|auth|credential)[A-Za-z0-9_-]*|[A-Za-z_][A-Za-z0-9-]*[_-]key(?:[_-]id)?|token|password|passwd|secret|key|api[_-]?key|auth|credential)[^\S\r\n]*[=:][^\S\r\n]*)(?:"((?:[^"\\]|\\[\s\S])*)"|"([^\r\n]*)$)"#,
    )
    .unwrap()
});
static SINGLE_QUOTED_ASSIGNMENT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?imR)(\b(?:[A-Za-z_][A-Za-z0-9_-]*(?:token|password|passwd|secret|auth|credential)[A-Za-z0-9_-]*|[A-Za-z_][A-Za-z0-9-]*[_-]key(?:[_-]id)?|token|password|passwd|secret|key|api[_-]?key|auth|credential)[^\S\r\n]*[=:][^\S\r\n]*)(?:'((?:[^'\\]|\\[\s\S])*)'|'([^\r\n]*)$)"#,
    )
    .unwrap()
});
static ASSIGNMENT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?i)(\b(?:[A-Za-z_][A-Za-z0-9_-]*(?:token|password|passwd|secret|auth|credential)[A-Za-z0-9_-]*|[A-Za-z_][A-Za-z0-9-]*[_-]key(?:[_-]id)?|token|password|passwd|secret|key|api[_-]?key|auth|credential)[^\S\r\n]*[=:][^\S\r\n]*)[^\s"'`,;]+"#,
    )
    .unwrap()
});
static JWT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{8,}\b").unwrap()
});
static AWS_KEY_ID: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b").unwrap());
static PROVIDER_TOKEN: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\b(?:gh[pousr]_[A-Za-z0-9_]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,})\b").unwrap()
});
static QUOTED_ASSIGNMENT_OPEN: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?i)(\b(?:[A-Za-z_][A-Za-z0-9_-]*(?:token|password|passwd|secret|auth|credential)[A-Za-z0-9_-]*|[A-Za-z_][A-Za-z0-9-]*[_-]key(?:[_-]id)?|token|password|passwd|secret|key|api[_-]?key|auth|credential)[^\S\r\n]*[=:][^\S\r\n]*)(["'])"#,
    )
    .unwrap()
});

fn last_pem_marker(line: &str) -> Option<bool> {
    let begin = line.rfind("-----BEGIN ");
    let end = line.rfind("-----END ");
    match (begin, end) {
        (None, None) => None,
        (Some(_), None) => Some(true),
        (None, Some(_)) => Some(false),
        (Some(begin), Some(end)) => Some(begin > end),
    }
}

/// Redact credentials commonly emitted by CI tools while retaining ordinary
/// diagnostics and line structure.
pub fn redact(text: &str) -> String {
    // Replace PEM contents line-by-line so a stack of log lines remains a
    // stack of log lines and neither the header nor the key material survives.
    // A tail can begin after the BEGIN delimiter was evicted by an upstream
    // provider. If the first PEM framing marker is END, conservatively treat
    // the entire preceding prefix as key material.
    let mut seen_begin = false;
    let mut unmatched_end = false;
    for part in text.split_inclusive('\n') {
        let line = part.strip_suffix('\n').unwrap_or(part);
        match last_pem_marker(line) {
            Some(true) => seen_begin = true,
            Some(false) if !seen_begin => {
                unmatched_end = true;
                break;
            }
            _ => {}
        }
    }
    let mut in_pem = unmatched_end;
    let mut pem_safe = String::with_capacity(text.len());
    for part in text.split_inclusive('\n') {
        let line = part.strip_suffix('\n').unwrap_or(part);
        let marker = last_pem_marker(line);
        let has_marker = marker.is_some();
        if marker == Some(true) {
            in_pem = true;
        }
        if in_pem || has_marker {
            pem_safe.push_str(REDACTION_MARKER);
        } else {
            pem_safe.push_str(line);
        }
        if let Some(begin) = marker {
            in_pem = begin;
        }
        if part.ends_with('\n') {
            pem_safe.push('\n');
        }
    }

    let s = URL_USERINFO.replace_all(&pem_safe, format!("$1{REDACTION_MARKER}@"));
    let s = URL_PASSWORD.replace_all(&s, format!("$1{REDACTION_MARKER}@"));
    let s = AUTH_HEADER.replace_all(&s, format!("$1{REDACTION_MARKER}"));
    let s = BEARER.replace_all(&s, format!("$1{REDACTION_MARKER}"));
    let s = DOUBLE_QUOTED_ASSIGNMENT.replace_all(&s, |caps: &regex::Captures<'_>| {
        quoted_assignment_replacement(caps, '"')
    });
    let s = SINGLE_QUOTED_ASSIGNMENT.replace_all(&s, |caps: &regex::Captures<'_>| {
        quoted_assignment_replacement(caps, '\'')
    });
    let s = ASSIGNMENT.replace_all(&s, format!("$1{REDACTION_MARKER}"));
    let s = JWT.replace_all(&s, REDACTION_MARKER);
    let s = AWS_KEY_ID.replace_all(&s, REDACTION_MARKER);
    PROVIDER_TOKEN
        .replace_all(&s, REDACTION_MARKER)
        .into_owned()
}

/// A closed quoted value (group 2) is masked through its closing quote with
/// its line breaks kept; an unterminated one (group 3) is masked to end of line.
fn quoted_assignment_replacement(caps: &regex::Captures<'_>, quote: char) -> String {
    match caps.get(2) {
        Some(value) => masked_quoted_assignment(&caps[1], quote, value.as_str()),
        None => format!("{}{quote}{REDACTION_MARKER}", &caps[1]),
    }
}

fn masked_quoted_assignment(prefix: &str, quote: char, value: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + REDACTION_MARKER.len() + 2 + value.len());
    out.push_str(prefix);
    out.push(quote);
    out.push_str(REDACTION_MARKER);
    for ch in value.chars() {
        if ch == '\r' || ch == '\n' {
            out.push(ch);
        }
    }
    out.push(quote);
    out
}

/// Whether redaction changed the supplied text, including text already
/// redacted by a streaming provider collector.
pub fn redaction_changed(raw: &str) -> bool {
    redact(raw) != raw || raw.contains(REDACTION_MARKER)
}

/// Name the first well-known credential shape found in `text`, never the
/// value. High-confidence shapes only (private key block, URL userinfo, JWT,
/// AWS access key id, provider token): absence is not proof of no secret.
///
/// Cost: callers scan at most `ARTIFACT_MAX_BYTES` (1 MiB) and the `regex`
/// crate matches in linear time, so no second size cap is needed here.
pub fn contains_known_credential(text: &str) -> Option<&'static str> {
    if text
        .lines()
        .any(|line| line.contains("PRIVATE KEY") && last_pem_marker(line).is_some())
    {
        Some("private key")
    } else if URL_USERINFO.is_match(text) || URL_PASSWORD.is_match(text) {
        Some("url credentials")
    } else if JWT.is_match(text) {
        Some("jwt")
    } else if AWS_KEY_ID.is_match(text) {
        Some("aws access key id")
    } else if PROVIDER_TOKEN.is_match(text) {
        Some("provider token")
    } else {
        None
    }
}

/// Redact one complete provider line while preserving PEM framing state across
/// lines. The caller must bound the line before calling this helper.
pub fn redact_stream_line(line: &[u8], in_pem: &mut bool) -> String {
    redact_stream_line_tracked(line, in_pem).0
}

/// Redact a complete line while carrying quoted credential state across lines.
/// The state also handles provider tails whose opening credential line is
/// retained but truncated before the closing quote.
pub fn redact_stream_line_with_quote_state(
    line: &[u8],
    in_pem: &mut bool,
    quoted_secret: &mut Option<char>,
) -> String {
    let Ok(line) = std::str::from_utf8(line) else {
        return format!(
            "{REDACTION_MARKER}{}",
            if line.ends_with(b"\n") { "\n" } else { "" }
        );
    };
    let (body, newline) = line
        .strip_suffix('\n')
        .map_or((line, ""), |body| (body, "\n"));
    let (body, cr) = body
        .strip_suffix('\r')
        .map_or((body, ""), |body| (body, "\r"));
    let marker = last_pem_marker(body);
    if marker == Some(true) {
        *in_pem = true;
    }
    let result = if *in_pem || marker.is_some() {
        REDACTION_MARKER.to_owned()
    } else {
        redact_stream_quoted_body(body, quoted_secret)
    };
    if let Some(begin) = marker {
        *in_pem = begin;
    }
    format!("{result}{cr}{newline}")
}

fn find_unescaped_quote(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (index, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            return Some(index);
        }
    }
    None
}

fn redact_stream_quoted_body(body: &str, quoted_secret: &mut Option<char>) -> String {
    let mut out = String::new();
    let mut rest = body;
    loop {
        if let Some(quote) = *quoted_secret {
            if let Some(end) = find_unescaped_quote(rest, quote) {
                out.push_str(REDACTION_MARKER);
                out.push(quote);
                *quoted_secret = None;
                rest = &rest[end + quote.len_utf8()..];
                continue;
            }
            out.push_str(REDACTION_MARKER);
            return out;
        }
        let Some(captures) = QUOTED_ASSIGNMENT_OPEN.captures(rest) else {
            out.push_str(&redact(rest));
            return out;
        };
        let Some(full) = captures.get(0) else {
            out.push_str(&redact(rest));
            return out;
        };
        let Some(quote_capture) = captures.get(2) else {
            out.push_str(&redact(rest));
            return out;
        };
        let quote = quote_capture.as_str().chars().next().unwrap_or('"');
        let after = &rest[full.end()..];
        out.push_str(&redact(&rest[..full.start()]));
        out.push_str(&captures[1]);
        out.push(quote);
        if let Some(end) = find_unescaped_quote(after, quote) {
            out.push_str(REDACTION_MARKER);
            out.push(quote);
            rest = &after[end + quote.len_utf8()..];
        } else {
            out.push_str(REDACTION_MARKER);
            *quoted_secret = Some(quote);
            return out;
        }
    }
}

/// As [`redact_stream_line`], also returning the last PEM marker on the line.
/// `Some(true)` is a BEGIN marker and `Some(false)` is an END marker. Keeping
/// this detail beside the redaction result lets bounded collectors apply the
/// conservative policy for a tail whose retained prefix starts mid-key.
pub fn redact_stream_line_tracked(line: &[u8], in_pem: &mut bool) -> (String, Option<bool>) {
    let Ok(line) = std::str::from_utf8(line) else {
        return (
            format!(
                "{REDACTION_MARKER}{}",
                if line.ends_with(b"\n") { "\n" } else { "" }
            ),
            None,
        );
    };
    let (body, newline) = line
        .strip_suffix('\n')
        .map_or((line, ""), |body| (body, "\n"));
    let (body, cr) = body
        .strip_suffix('\r')
        .map_or((body, ""), |body| (body, "\r"));
    let marker = last_pem_marker(body);
    let has_marker = marker.is_some();
    if marker == Some(true) {
        *in_pem = true;
    }
    let result = if *in_pem || has_marker {
        REDACTION_MARKER.to_string()
    } else {
        redact(body)
    };
    if let Some(begin) = marker {
        *in_pem = begin;
    }
    (format!("{result}{cr}{newline}"), marker)
}

/// Replace all currently retained lines after a provider tail ends a PEM block
/// that had no retained BEGIN marker. Line count and line endings are kept;
/// callers must reapply their byte/line caps after this operation.
pub fn redact_retained_on_unmatched_end(
    lines: &mut VecDeque<String>,
    kept_bytes: &mut usize,
    already_redacted: &mut bool,
) {
    if *already_redacted {
        return;
    }
    for line in lines.iter_mut() {
        let newline = if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else if line.ends_with('\r') {
            "\r"
        } else {
            ""
        };
        *line = format!("{REDACTION_MARKER}{newline}");
    }
    *kept_bytes = lines.iter().map(String::len).sum();
    *already_redacted = true;
}

/// Select the terminal run identities retained by a configured cache policy.
pub fn retained_run_ids(run_ids_newest_first: &[String], keep: usize) -> BTreeSet<String> {
    run_ids_newest_first.iter().take(keep).cloned().collect()
}

/// Compare the full candidate identity, including the PR head SHA.
pub fn same_candidate(a: &CiLogCandidate, b: &CiLogCandidate) -> bool {
    a == b
}

/// A cached log is evidence only for a known equal run head, and only when
/// the job did not finish after the log was captured.
pub fn cached_log_is_evidence_for(
    entry: &CiLogEntry,
    run_sha: &str,
    job_finished_at: Option<&str>,
) -> bool {
    if entry.head_sha.trim().is_empty() || run_sha.trim().is_empty() || entry.head_sha != run_sha {
        return false;
    }
    if let Some(finished_at) = job_finished_at.and_then(crate::ci::epoch_secs)
        && finished_at > entry.fetched_at
    {
        return false;
    }
    true
}

/// Cached logs match only an exact, known provider context.
pub fn cached_log_context_matches(entry: &CiLogEntry, current: Option<&str>) -> bool {
    current.is_some_and(|context| !context.is_empty() && entry.context == context)
}

/// A log is evidence only for the attempt it was captured for. A provider
/// attempt never matches an unknown/legacy log, and providers without attempts
/// match only entries whose attempt is also unknown.
pub fn cached_log_attempt_matches(entry: &CiLogEntry, run_attempt: Option<u64>) -> bool {
    entry.attempt == run_attempt
}

/// Unknown-head log entries may be shown from a provider fetch, but never
/// persisted as cache evidence.
pub fn cacheable_log_entry(entry: &CiLogEntry) -> bool {
    !entry.head_sha.trim().is_empty()
}

/// Number of complete log lines retained before the first failure marker.
pub const FAILURE_CONTEXT_LINES: usize = 20;

const EARLIER_OMITTED: &str = "... earlier log lines omitted ...\n";
const LATER_OMITTED: &str = "... later log lines omitted ...\n";

/// Whether a bounded log payload is a failure-anchored window rather than a
/// plain newest-line tail.
pub fn is_failure_window(text: &str) -> bool {
    text.starts_with(EARLIER_OMITTED)
        || text.ends_with(LATER_OMITTED)
        || (!text.ends_with('\n') && text.lines().next().is_some_and(crate::ci::line_is_failure))
}

/// Keep a bounded window around the first failure line for stored and served
/// logs. If the newest-line tail already contains that failure (or there is no
/// failure), output is identical to [`bounded_tail`]. [`failure_excerpt`]
/// remains the byte-only window used for prompts.
pub fn bounded_window(text: &str, max_lines: usize, max_bytes: usize) -> (String, bool) {
    let (tail, truncated) = bounded_tail(text, max_lines, max_bytes);
    if !truncated || max_lines == 0 || max_bytes == 0 {
        return (tail, truncated);
    }

    let chunks: Vec<&str> = text.split_inclusive('\n').collect();
    let Some(anchor) = chunks
        .iter()
        .position(|chunk| crate::ci::line_is_failure(chunk.trim_end_matches(['\r', '\n'])))
    else {
        return (tail, truncated);
    };

    let tail_start = text.len() - tail.len();
    let anchor_start: usize = chunks[..anchor].iter().map(|chunk| chunk.len()).sum();
    if anchor_start >= tail_start {
        return (tail, truncated);
    }

    (
        build_bounded_window(&chunks, anchor, max_lines, max_bytes),
        true,
    )
}

/// Redact and window a log for a reader. A caller's `requested_lines` can only
/// narrow the configured policy; both limits stay under the hard ceilings.
pub fn served_window(
    text: &str,
    requested_lines: Option<usize>,
    policy_lines: usize,
    policy_bytes: usize,
) -> (String, bool) {
    let lines = requested_lines
        .map_or(policy_lines, |requested| requested.min(policy_lines))
        .min(HARD_MAX_LOG_LINES);
    let bytes = policy_bytes.min(HARD_MAX_LOG_BYTES);
    bounded_window(&redact(text), lines, bytes)
}

fn build_bounded_window(
    chunks: &[&str],
    anchor: usize,
    max_lines: usize,
    max_bytes: usize,
) -> String {
    let context_lines = FAILURE_CONTEXT_LINES.min(max_lines.saturating_sub(1) / 4);
    let context_start = anchor.saturating_sub(context_lines);
    let has_earlier = anchor > 0;
    let has_later = anchor + 1 < chunks.len();
    let anchor_chunk = chunks[anchor];

    let mut include_earlier = has_earlier
        && max_lines > 1
        && anchor_chunk.len() <= max_bytes.saturating_sub(EARLIER_OMITTED.len());
    let earlier_bytes = if include_earlier {
        EARLIER_OMITTED.len()
    } else {
        0
    };
    let anchor_budget = max_bytes - earlier_bytes;
    let anchor_bytes = if anchor_chunk.len() <= anchor_budget {
        anchor_chunk.len()
    } else {
        floor_char_boundary(anchor_chunk, anchor_budget)
    };
    let anchor_text = &anchor_chunk[..anchor_bytes];

    if anchor_bytes < anchor_chunk.len() {
        return anchor_text.to_owned();
    }

    let reserve_later = has_later
        && max_lines > 1 + usize::from(include_earlier)
        && anchor_bytes
            <= max_bytes
                .saturating_sub(earlier_bytes)
                .saturating_sub(LATER_OMITTED.len());
    let later_bytes = if reserve_later {
        LATER_OMITTED.len()
    } else {
        0
    };
    let content_budget = max_bytes - earlier_bytes - later_bytes - anchor_bytes;
    let line_budget = max_lines - 1 - usize::from(include_earlier) - usize::from(reserve_later);

    let mut context = Vec::new();
    let mut used_context_bytes = 0;
    for chunk in chunks[context_start..anchor].iter().rev().take(line_budget) {
        if used_context_bytes + chunk.len() > content_budget {
            break;
        }
        used_context_bytes += chunk.len();
        context.push(*chunk);
    }
    context.reverse();

    if include_earlier && anchor.saturating_sub(context.len()) == 0 {
        include_earlier = false;
    }

    let include_later = has_later
        && max_lines > context.len() + 1 + usize::from(include_earlier)
        && used_context_bytes + anchor_bytes
            <= max_bytes
                .saturating_sub(if include_earlier {
                    EARLIER_OMITTED.len()
                } else {
                    0
                })
                .saturating_sub(LATER_OMITTED.len());
    let later_bytes = if include_later {
        LATER_OMITTED.len()
    } else {
        0
    };

    let mut out = String::new();
    if include_earlier {
        out.push_str(EARLIER_OMITTED);
    }
    for chunk in &context {
        out.push_str(chunk);
    }
    out.push_str(anchor_text);

    let earlier_bytes = if include_earlier {
        EARLIER_OMITTED.len()
    } else {
        0
    };
    let mut used_bytes = earlier_bytes + used_context_bytes + anchor_bytes;
    let used_lines = usize::from(include_earlier) + context.len() + 1;
    let forward_lines = max_lines - used_lines - usize::from(include_later);
    let mut next = anchor + 1;
    for chunk in chunks.iter().skip(next).take(forward_lines) {
        if used_bytes + chunk.len() > max_bytes - later_bytes {
            break;
        }
        out.push_str(chunk);
        used_bytes += chunk.len();
        next += 1;
    }
    if include_later && next < chunks.len() {
        out.push_str(LATER_OMITTED);
    }
    out
}

/// Keep a bounded excerpt around the first recognizable failure line.
///
/// Without a failure marker, this keeps the newest complete lines. Omission
/// markers are included when they fit, and the result always respects the byte
/// budget without splitting a UTF-8 character.
pub fn failure_excerpt(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }

    let chunks: Vec<&str> = text.split_inclusive('\n').collect();
    let anchor = chunks
        .iter()
        .position(|chunk| crate::ci::line_is_failure(chunk.trim_end_matches(['\r', '\n'])));

    let Some(anchor) = anchor else {
        let marker = if EARLIER_OMITTED.len() <= max_bytes {
            EARLIER_OMITTED
        } else {
            ""
        };
        let content_budget = max_bytes - marker.len();
        let (tail, _) = bounded_tail(text, usize::MAX, content_budget);
        if !tail.is_empty() {
            let mut excerpt = String::with_capacity(marker.len() + tail.len());
            excerpt.push_str(marker);
            excerpt.push_str(&tail);
            return excerpt;
        }

        let last = chunks.last().copied().unwrap_or("");
        let cut = floor_char_boundary(last, content_budget);
        let mut excerpt = String::with_capacity(marker.len() + cut);
        excerpt.push_str(marker);
        excerpt.push_str(&last[..cut]);
        return excerpt;
    };

    let mut start = anchor.saturating_sub(FAILURE_CONTEXT_LINES);
    let has_later = anchor + 1 < chunks.len();
    let mut context_bytes: usize = chunks[start..anchor].iter().map(|line| line.len()).sum();
    let projected_markers = if EARLIER_OMITTED.len() <= max_bytes {
        EARLIER_OMITTED.len()
            + if has_later && LATER_OMITTED.len() <= max_bytes - EARLIER_OMITTED.len() {
                LATER_OMITTED.len()
            } else {
                0
            }
    } else {
        0
    };
    let needs_earlier =
        start > 0 || (projected_markers > 0 && context_bytes > (max_bytes - projected_markers) / 4);
    let mut keep_earlier = needs_earlier && EARLIER_OMITTED.len() <= max_bytes;
    let mut marker_bytes = 0;
    if keep_earlier {
        marker_bytes += EARLIER_OMITTED.len();
    }
    let keep_later = has_later && LATER_OMITTED.len() <= max_bytes - marker_bytes;
    if keep_later {
        marker_bytes += LATER_OMITTED.len();
    }
    let content_budget = max_bytes - marker_bytes;

    // Context gets at most one quarter of the content budget. If necessary,
    // discard its oldest lines first and mark the resulting gap when possible.
    let context_budget = content_budget / 4;
    while context_bytes > context_budget && start < anchor {
        context_bytes -= chunks[start].len();
        start += 1;
        keep_earlier = true;
    }

    let mut content = String::with_capacity(content_budget);
    for line in &chunks[start..anchor] {
        content.push_str(line);
    }
    let mut used = content.len();
    let mut next = anchor;
    while next < chunks.len() {
        let line = chunks[next];
        if line.len() <= content_budget - used {
            content.push_str(line);
            used += line.len();
            next += 1;
        } else if next == anchor {
            let available = content_budget - used;
            let cut = floor_char_boundary(line, available);
            content.push_str(&line[..cut]);
            next += 1;
            break;
        } else {
            break;
        }
    }
    let omitted_later = next < chunks.len();

    // A marker can only be emitted if its full bytes fit. Content was already
    // budgeted with markers when possible; for a newly discovered context gap,
    // emit it only if doing so still respects the cap.
    let mut excerpt = String::with_capacity(max_bytes);
    if keep_earlier
        && excerpt.len()
            + EARLIER_OMITTED.len()
            + content.len()
            + usize::from(omitted_later && keep_later) * LATER_OMITTED.len()
            <= max_bytes
    {
        excerpt.push_str(EARLIER_OMITTED);
    }
    excerpt.push_str(&content);
    if omitted_later && keep_later && excerpt.len() + LATER_OMITTED.len() <= max_bytes {
        excerpt.push_str(LATER_OMITTED);
    }
    excerpt
}

/// Bounded, redacted CI-log evidence for a PR repair prompt.
///
/// Only cached entries captured for `head_sha` are included. When no cached
/// entry was captured for this head, callers keep their URL fallback.
pub fn pr_repair_excerpt(
    entries: &[CiLogEntry],
    head_sha: &str,
    max_bytes: usize,
) -> Option<String> {
    if head_sha.trim().is_empty() {
        return None;
    }

    let mut latest_by_job = std::collections::BTreeMap::<(&str, &str), &CiLogEntry>::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.head_sha == head_sha && !entry.text.trim().is_empty())
    {
        let key = (entry.run_id.as_str(), entry.job_id.as_str());
        let replace = latest_by_job.get(&key).is_none_or(|current| {
            (entry.attempt.unwrap_or(0), entry.fetched_at)
                > (current.attempt.unwrap_or(0), current.fetched_at)
        });
        if replace {
            latest_by_job.insert(key, entry);
        }
    }
    let mut matching: Vec<&CiLogEntry> = latest_by_job.into_values().collect();
    matching.sort_by(|left, right| {
        right
            .fetched_at
            .cmp(&left.fetched_at)
            .then_with(|| left.run_id.cmp(&right.run_id))
            .then_with(|| left.job_id.cmp(&right.job_id))
    });

    let mut out = String::new();
    let mut remaining = max_bytes;
    for entry in matching {
        let name: String = entry
            .job_name
            .chars()
            .map(|character| {
                if character.is_control() {
                    ' '
                } else {
                    character
                }
            })
            .collect();
        let heading = format!("--- job {name} (run {}) ---\n", entry.run_id);
        if heading.len() >= remaining {
            break;
        }

        out.push_str(&heading);
        remaining -= heading.len();
        let body = failure_excerpt(&redact(&entry.text), remaining);
        out.push_str(&body);
        remaining -= body.len();
        if !body.ends_with('\n') && remaining > 0 {
            out.push('\n');
            remaining -= 1;
        }
    }

    (!out.is_empty()).then_some(out)
}

fn floor_char_boundary(text: &str, mut byte: usize) -> usize {
    byte = byte.min(text.len());
    while !text.is_char_boundary(byte) {
        byte -= 1;
    }
    byte
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inert_controls_renders_osc_csi_apc_dcs_and_c1_visibly() {
        let hostile = concat!(
            "ordinary ",
            "\u{1b}]52;c;secret\u{7}",
            "\u{1b}[31mred",
            "\u{1b}_apc\u{1b}\\",
            "\u{1b}Pdcs\u{1b}\\",
            "\u{009b}31m",
            "\u{009d}osc\u{009c}"
        );

        assert_eq!(
            inert_controls(hostile),
            "ordinary ^[]52;c;secret\\u{7}^[[31mred^[_apc^[\\^[Pdcs^[\\\\u{9b}31m\\u{9d}osc\\u{9c}"
        );
    }

    #[test]
    fn inert_controls_handles_every_c0_del_and_c1_control() {
        for codepoint in (0x00..=0x1f).chain([0x7f]).chain(0x80..=0x9f) {
            let character = char::from_u32(codepoint).expect("control codepoint is a scalar");
            let text = character.to_string();
            let rendered = inert_controls(&text);
            let expected = match character {
                '\n' => "\n".to_string(),
                '\t' => "\t".to_string(),
                '\u{1b}' => "^[".to_string(),
                '\u{7f}' => "^?".to_string(),
                _ => format!(r"\u{{{codepoint:x}}}"),
            };
            assert_eq!(rendered, expected, "U+{codepoint:04X}");
        }
    }

    #[test]
    fn inert_controls_preserves_crlf_clean_text_and_split_controls() {
        for input in ["ordinary text\n", "ordinary\ttext", "ordinary\r\ntext"] {
            let rendered = inert_controls(input);
            assert_eq!(rendered, input);
            assert!(matches!(rendered, Cow::Borrowed(_)));
        }
        assert_eq!(
            inert_controls("split starts\u{1b}\n[2J remains text"),
            "split starts^[\n[2J remains text"
        );
        assert_eq!(inert_controls("one\rtwo"), "one\\u{d}two");
    }

    #[test]
    fn contains_known_credential_names_each_shape() {
        let pem = format!(
            "{}\nMIIBVgIBADANBgkq\n{}\n",
            concat!("-----BE", "GIN PRIVATE KEY-----"),
            concat!("-----E", "ND PRIVATE KEY-----")
        );
        let cases = [
            (format!("ghp_{}", "a".repeat(36)), "provider token"),
            ("eyJabcdefghijk.abcde.lmnopqrstuv".to_string(), "jwt"),
            (format!("AKIA{}", "A".repeat(16)), "aws access key id"),
            (pem, "private key"),
            (
                "https://alice:pw@example.test/x".to_string(),
                "url credentials",
            ),
        ];
        for (text, kind) in cases {
            assert_eq!(contains_known_credential(&text), Some(kind), "{kind}");
        }
    }

    #[test]
    fn contains_known_credential_ignores_ordinary_prose() {
        for text in [
            "token: expired\npassword policy reviewed\nmonkey=ordinary\n# key = value\n",
            "# Handoff\n\nSee https://example.test/a@b for details.\n- reviewed the diff\n",
        ] {
            assert_eq!(contains_known_credential(text), None, "{text:?}");
        }
    }

    #[test]
    fn cached_log_attempt_matches_requires_equal_attempts() {
        let attempt_one = CiLogEntry {
            attempt: Some(1),
            ..CiLogEntry::default()
        };
        assert!(cached_log_attempt_matches(&attempt_one, Some(1)));
        assert!(!cached_log_attempt_matches(&attempt_one, Some(2)));
        assert!(!cached_log_attempt_matches(&attempt_one, None));
        let unknown = CiLogEntry::default();
        assert!(cached_log_attempt_matches(&unknown, None));
        assert!(!cached_log_attempt_matches(&unknown, Some(1)));
    }

    #[test]
    fn redaction_changed_reports_redactor_output() {
        assert!(!redaction_changed("ordinary\n"));
        assert!(redaction_changed(&format!("token={}\n", "SYNTHETIC")));
        assert!(redaction_changed(&format!(
            "{REDACTION_MARKER}\nordinary\n"
        )));
    }

    #[test]
    fn new_entry_records_redaction_changed() {
        let ordinary = CiLogEntry::new("/wt", "1", "2", "job", "ordinary\n", 10, 1024, 1);
        assert_eq!(ordinary.redaction_changed, Some(false));
        assert_eq!(ordinary.attempt, None);
        let secret = CiLogEntry::new("/wt", "1", "2", "job", "token=SYNTHETIC\n", 10, 1024, 1);
        assert_eq!(secret.redaction_changed, Some(true));
    }

    #[test]
    fn revalidated_marks_redaction_changed_only_when_the_text_changes() {
        let secret = CiLogEntry {
            text: "token=SYNTHETIC\n".into(),
            policy_version: 1,
            ..CiLogEntry::default()
        }
        .revalidated();
        assert_eq!(secret.redaction_changed, Some(true));
        let ordinary = CiLogEntry {
            text: "ordinary\n".into(),
            policy_version: 1,
            redaction_changed: None,
            ..CiLogEntry::default()
        }
        .revalidated();
        assert_eq!(ordinary.redaction_changed, None);
        let current = CiLogEntry {
            text: "token=SYNTHETIC\n".into(),
            policy_version: REDACTION_POLICY_VERSION,
            ..CiLogEntry::default()
        };
        assert_eq!(current.clone().revalidated(), current);
    }

    #[test]
    fn served_window_never_widens_past_the_configured_policy() {
        let text = (0..50).map(|n| format!("line {n}\n")).collect::<String>();

        let (served, truncated) = served_window(&text, Some(40), 10, 1 << 20);

        assert_eq!(served.lines().count(), 10);
        assert!(truncated);
    }

    #[test]
    fn served_window_narrows_on_request() {
        let text = (0..50).map(|n| format!("line {n}\n")).collect::<String>();

        let (narrowed, narrowed_truncated) = served_window(&text, Some(3), 10, 1 << 20);
        let (policy, policy_truncated) = served_window(&text, None, 10, 1 << 20);

        assert_eq!(narrowed.lines().count(), 3);
        assert!(narrowed_truncated);
        assert_eq!(policy.lines().count(), 10);
        assert!(policy_truncated);
    }

    #[test]
    fn served_window_redacts_cached_text() {
        let (served, _) = served_window("token=plain-secret\nok\n", None, 100, 4096);

        assert!(!served.contains("plain-secret"));
        assert!(served.contains(REDACTION_MARKER));
    }

    #[test]
    fn served_window_clamps_to_hard_caps() {
        assert_eq!(
            served_window("a\n", None, usize::MAX, usize::MAX),
            ("a\n".to_string(), false)
        );
    }

    #[test]
    fn tail_keeps_newest_complete_lines_and_marks_truncation() {
        let (out, truncated) = bounded_tail("old\nnew-é\n", 1, 32);
        assert_eq!(out, "new-é\n");
        assert!(truncated);
        let (out, truncated) = bounded_tail("éé\nlast\n", 10, 6);
        assert_eq!(out, "last\n");
        assert!(truncated);
    }

    #[test]
    fn bounded_window_keeps_a_failure_older_than_the_tail() {
        let mut text = (0..5_000)
            .map(|line| format!("ok line {line}\n"))
            .collect::<String>();
        text = text.replacen("ok line 100\n", "error: boom\n", 1);

        let (window, truncated) = bounded_window(&text, 2_000, 1 << 20);

        assert!(window.contains("error: boom"));
        assert!(window.starts_with(EARLIER_OMITTED));
        assert!(window.ends_with(LATER_OMITTED));
        assert!(window.lines().count() <= 2_000);
        assert!(window.len() <= 1 << 20);
        assert!(truncated);
    }

    #[test]
    fn entry_new_stores_the_first_failure_of_a_long_log() {
        let mut text = (0..5_000)
            .map(|line| format!("ok line {line}\n"))
            .collect::<String>();
        text = text.replacen("ok line 100\n", "error: boom\n", 1);

        let entry = CiLogEntry::new("/wt", "run", "job", "tests", &text, 2_000, 1 << 20, 1);

        assert!(entry.text.contains("error: boom"));
        assert!(entry.truncated);
    }

    #[test]
    fn bounded_window_at_start_omits_the_earlier_marker() {
        let text = format!("error: first\n{}", "later line\n".repeat(100));

        let (window, truncated) = bounded_window(&text, 10, 512);

        assert!(window.starts_with("error: first\n"));
        assert!(!window.starts_with(EARLIER_OMITTED));
        assert!(window.ends_with(LATER_OMITTED));
        assert!(truncated);
    }

    #[test]
    fn bounded_window_marks_context_dropped_near_the_log_start() {
        let text = format!(
            "old line\n{}\nerror: failure\n{}",
            "x".repeat(80),
            "later\n".repeat(20)
        );

        let (window, truncated) = bounded_window(&text, 10, 100);

        assert!(window.starts_with(EARLIER_OMITTED));
        assert!(window.contains("error: failure\n"));
        assert!(!window.contains(&"x".repeat(80)));
        assert!(truncated);
    }

    #[test]
    fn bounded_window_emits_only_a_cut_anchor_prefix() {
        let anchor = "error: é€💥\n";
        let text = format!("\n{anchor}\nlater\n");

        let (window, truncated) = bounded_window(&text, 10, 9);

        assert_eq!(window, &anchor[..9]);
        assert!(truncated);
    }

    #[test]
    fn failure_window_helper_distinguishes_windows_from_plain_tails() {
        assert!(!is_failure_window("ordinary tail\n"));
        assert!(is_failure_window(
            "... earlier log lines omitted ...\nerror: old\n"
        ));
        assert!(is_failure_window(
            "error: first\n... later log lines omitted ...\n"
        ));
    }

    #[test]
    fn bounded_window_respects_tiny_line_and_byte_limits() {
        let anchor = "error: é€💥 failed\n";
        let text = format!(
            "{}context before\n{anchor}{}",
            "old\n".repeat(30),
            "later\n".repeat(30)
        );
        let limits = [(1, 1 << 20), (2, 1 << 20), (5, 64), (3, 16), (50, 40)];
        let results = limits
            .into_iter()
            .map(|(max_lines, max_bytes)| {
                let (window, _) = bounded_window(&text, max_lines, max_bytes);
                let line_count = window.lines().count();
                let contains_anchor = window.contains(anchor);
                (
                    max_lines,
                    max_bytes,
                    line_count,
                    window.len(),
                    contains_anchor,
                )
            })
            .collect::<Vec<_>>();

        for ((max_lines, max_bytes), (_, _, line_count, byte_count, contains_anchor)) in
            limits.into_iter().zip(results.iter())
        {
            assert!(
                *line_count <= max_lines && *byte_count <= max_bytes,
                "all bounded-window results: {results:?}"
            );
            if anchor.len() <= max_bytes {
                assert!(*contains_anchor, "all bounded-window results: {results:?}");
            }
        }
    }

    // Positive controls: these preserve the old payload byte-for-byte.
    #[test]
    fn bounded_window_equals_bounded_tail_without_a_failure() {
        let text = (0..5_000)
            .map(|line| format!("ordinary line {line}\n"))
            .collect::<String>();
        assert_eq!(
            bounded_window(&text, 2_000, 1 << 20),
            bounded_tail(&text, 2_000, 1 << 20)
        );
    }

    #[test]
    fn bounded_window_equals_bounded_tail_when_the_tail_has_the_failure() {
        let text = format!("{}error: recent\n", "ordinary\n".repeat(100));
        assert_eq!(
            bounded_window(&text, 10, 1 << 20),
            bounded_tail(&text, 10, 1 << 20)
        );
    }

    #[test]
    fn bounded_window_zero_limits_match_bounded_tail() {
        for limits in [(0, 100), (100, 0)] {
            assert_eq!(
                bounded_window("error: failure\n", limits.0, limits.1),
                (String::new(), true)
            );
        }
    }

    #[test]
    fn policy_version_new_entry_carries_the_current_version() {
        let entry = CiLogEntry::new("/wt", "run", "job", "tests", "ordinary\n", 10, 100, 1);
        assert_eq!(entry.policy_version, REDACTION_POLICY_VERSION);
    }

    #[test]
    fn policy_version_revalidated_re_redacts_older_entries() {
        let entry = CiLogEntry {
            text: "token=SYNTHETIC_TOKEN\nordinary\n".into(),
            policy_version: 1,
            ..Default::default()
        }
        .revalidated();

        assert!(!entry.text.contains("SYNTHETIC_TOKEN"));
        assert!(entry.text.contains("ordinary"));
        assert_eq!(entry.policy_version, REDACTION_POLICY_VERSION);
        assert!(entry.redacted);
    }

    #[test]
    fn policy_version_revalidated_masks_multiline_quoted_credentials() {
        let entry = CiLogEntry {
            text: "secret=\"cached-first\ncached-second\"\nerror: build failed\n".into(),
            policy_version: 2,
            ..Default::default()
        }
        .revalidated();

        assert!(!entry.text.contains("cached-first"));
        assert!(!entry.text.contains("cached-second"));
        assert!(entry.text.contains("error: build failed"));
        assert_eq!(entry.policy_version, REDACTION_POLICY_VERSION);
    }

    #[test]
    fn policy_version_revalidated_enforces_hard_bounds() {
        let entry = CiLogEntry {
            text: "x".repeat(HARD_MAX_LOG_BYTES + 1),
            policy_version: 1,
            ..Default::default()
        }
        .revalidated();

        assert!(entry.text.len() <= HARD_MAX_LOG_BYTES);
        assert!(entry.truncated);
    }

    #[test]
    fn policy_version_revalidated_keeps_current_and_newer_entries() {
        for policy_version in [REDACTION_POLICY_VERSION, u32::MAX] {
            let entry = CiLogEntry {
                text: "token=SYNTHETIC_TOKEN\n".into(),
                policy_version,
                ..Default::default()
            };
            assert_eq!(entry.clone().revalidated(), entry);
        }
    }

    #[test]
    fn policy_version_defaults_to_zero_for_json_without_it() {
        let entry: CiLogEntry = serde_json::from_str(
            r#"{"worktree":"/wt","run_id":"run","job_id":"job","job_name":"tests","text":"ordinary","truncated":false,"redacted":true,"fetched_at":1,"head_sha":""}"#,
        )
        .unwrap();

        assert_eq!(entry.policy_version, 0);
    }

    #[test]
    fn zero_limits_are_not_unlimited() {
        assert_eq!(bounded_tail("one\n", 0, 100), (String::new(), true));
        assert_eq!(bounded_tail("one\n", 100, 0), (String::new(), true));
    }

    #[test]
    fn failure_excerpt_windows_a_mid_log_failure() {
        let mut lines = (0..3_000)
            .map(|line| format!("ok step {line}\n"))
            .collect::<String>();
        lines.push_str("error: SYNTHETIC_MID failure\n");
        lines.push_str(
            &(3_000..6_000)
                .map(|line| format!("ok step {line}\n"))
                .collect::<String>(),
        );

        let excerpt = failure_excerpt(&lines, 16 * 1024);

        assert!(excerpt.contains("SYNTHETIC_MID"));
        assert!(excerpt.contains("ok step 2980\n"));
        assert!(excerpt.contains("ok step 2999\n"));
        assert!(excerpt.starts_with(EARLIER_OMITTED));
        assert!(excerpt.ends_with(LATER_OMITTED));
        assert!(excerpt.len() <= 16 * 1024);
    }

    #[test]
    fn failure_excerpt_marker_at_start_end_and_absent() {
        let at_start_log = format!("error: first\n{}", "ok after\n".repeat(100));
        let at_start = failure_excerpt(&at_start_log, 128);
        assert!(!at_start.starts_with(EARLIER_OMITTED));
        assert!(at_start.starts_with("error: first\n"));
        assert!(at_start.ends_with(LATER_OMITTED));

        let at_end_log = format!("{}error: last\n", "old line\n".repeat(100));
        let at_end = failure_excerpt(&at_end_log, 64);
        assert!(at_end.starts_with(EARLIER_OMITTED));
        assert!(at_end.contains("error: last\n"));
        assert!(!at_end.ends_with(LATER_OMITTED));

        let absent_log = format!("{}newest line\n", "old line\n".repeat(100));
        let absent = failure_excerpt(&absent_log, 64);
        assert!(absent.starts_with(EARLIER_OMITTED));
        assert!(absent.ends_with("newest line\n"));

        let tiny = failure_excerpt(&"ordinary line\n".repeat(20), 8);
        assert!(tiny.len() <= 8);
        assert!(!tiny.starts_with(EARLIER_OMITTED));

        assert_eq!(failure_excerpt("short log\n", 64), "short log\n");
        assert_eq!(failure_excerpt("anything\n", 0), "");

        let mut early_anchor_log = (0..4)
            .map(|line| format!("context {line:02} {}\n", "x".repeat(16)))
            .collect::<String>();
        early_anchor_log.push_str("error: early failure\n");
        early_anchor_log.push_str(
            &(5..20)
                .map(|line| format!("later line {line}\n"))
                .collect::<String>(),
        );
        let early_anchor = failure_excerpt(&early_anchor_log, 128);
        assert!(early_anchor.starts_with(EARLIER_OMITTED));
        assert!(early_anchor.contains("error: early failure\n"));
        assert!(early_anchor.len() <= 128);
    }

    #[test]
    fn failure_excerpt_never_splits_utf8_or_exceeds_the_budget() {
        let text = format!("error: {}", "é".repeat(20_000));
        for budget in (1..=64).chain([16 * 1024]) {
            let excerpt = failure_excerpt(&text, budget);
            assert!(
                excerpt.len() <= budget,
                "budget {budget}, got {}",
                excerpt.len()
            );
            assert!(excerpt.is_char_boundary(excerpt.len()));
            assert_eq!(
                String::from_utf8(excerpt.clone().into_bytes()).unwrap(),
                excerpt
            );
        }
    }

    #[test]
    fn redacts_supported_secret_shapes_and_keeps_diagnostics() {
        let text = concat!(
            "Authorization: Bearer top-secret\n",
            "url=https://alice:password@example.test/x\n",
            "token=plain-secret password: other-secret\n",
            "KEY=plain-key PRIVATE_KEY=private-key ACCESS_KEY=access-key\n",
            "monkey=ordinary-diagnostic\n",
            "jwt eyJabcdefghijk.abcde.lmnopqrstuv\n",
            "AWS AKIA1234567890ABCDEF\n",
            "ghp_123456789012345678901234567890123456\n",
            "glpat-123456789012345678901234567890123456\n",
            "-----BEGIN PRIVATE KEY-----\nsecret-pem\n-----END PRIVATE KEY-----\n",
            "cargo: warning: ordinary diagnostic\n",
        );
        let out = redact(text);
        for secret in [
            "top-secret",
            "password@example",
            "plain-secret",
            "other-secret",
            "plain-key",
            "private-key",
            "access-key",
            "eyJabcdefghijk.abcde.lmnopqrstuv",
            "AKIA1234567890ABCDEF",
            "ghp_123456789012345678901234567890123456",
            "glpat-123456789012345678901234567890123456",
            "secret-pem",
        ] {
            assert!(!out.contains(secret), "secret survived: {secret} in {out}");
        }
        assert!(out.contains(REDACTION_MARKER));
        assert!(out.contains("ordinary diagnostic"));
        assert!(out.contains("ordinary-diagnostic"));
        assert_eq!(out.lines().count(), text.lines().count());
    }

    #[test]
    fn redacts_escaped_quote_delimiters_in_quoted_credentials() {
        let text = concat!(
            "password=\"prefix\\\"SYNTHETIC_SUFFIX\" ordinary\n",
            "token='prefix\\'SYNTHETIC_SINGLE' tail\n",
        );
        let out = redact(text);
        for leaked in ["prefix", "SYNTHETIC_SUFFIX", "SYNTHETIC_SINGLE"] {
            assert!(!out.contains(leaked), "secret survived: {leaked} in {out}");
        }
        assert!(out.contains("ordinary"));
        assert!(out.contains("tail"));
        assert_eq!(out.lines().count(), text.lines().count());

        let mut in_pem = false;
        let mut quoted_secret = None;
        let streamed: String = text
            .split_inclusive('\n')
            .map(|line| {
                redact_stream_line_with_quote_state(
                    line.as_bytes(),
                    &mut in_pem,
                    &mut quoted_secret,
                )
            })
            .collect();
        for leaked in ["prefix", "SYNTHETIC_SUFFIX", "SYNTHETIC_SINGLE"] {
            assert!(
                !streamed.contains(leaked),
                "secret survived: {leaked} in {streamed}"
            );
        }
        assert!(streamed.contains("ordinary"));
        assert!(streamed.contains("tail"));
        assert_eq!(quoted_secret, None);

        let cached = CiLogEntry {
            text: text.into(),
            policy_version: 3,
            ..Default::default()
        }
        .revalidated();
        assert!(!cached.text.contains("SYNTHETIC_SUFFIX"));
        assert!(!cached.text.contains("SYNTHETIC_SINGLE"));
        assert_eq!(cached.policy_version, REDACTION_POLICY_VERSION);
    }

    /// A secret key at the end of a line (an interactive `Password:` prompt, a
    /// bare `Authorization:` header) must not swallow the next log line: the
    /// whole-text and streaming paths must both preserve diagnostics after the
    /// quoted value closes.
    #[test]
    fn redaction_never_crosses_a_line_boundary() {
        let text = concat!(
            "Enter password:\n",
            "error: authentication failed\n",
            "Authorization:\n",
            "error: build failed here\n",
            "bearer\n",
            "fatal: not a git repository\n",
            "secret=\"unterminated\n",
            "secret-continuation\"\n",
            "error: next line\n",
        );
        let out = redact(text);
        assert_eq!(out.lines().count(), text.lines().count(), "{out}");
        assert!(out.contains("error: authentication failed\n"), "{out}");
        assert!(out.contains("error: build failed here\n"), "{out}");
        assert!(out.contains("fatal: not a git repository\n"), "{out}");
        assert!(out.contains("error: next line\n"), "{out}");
        let mut in_pem = false;
        let mut quoted_secret = None;
        let streamed: String = text
            .split_inclusive('\n')
            .map(|line| {
                redact_stream_line_with_quote_state(
                    line.as_bytes(),
                    &mut in_pem,
                    &mut quoted_secret,
                )
            })
            .collect();
        assert_eq!(streamed.lines().count(), text.lines().count());
        assert!(!streamed.contains("unterminated"));
        assert!(!streamed.contains("secret-continuation"));
        assert!(streamed.contains("error: next line\n"));
    }

    #[test]
    fn redaction_keeps_unicode_whitespace_and_multiline_quoted_values_private() {
        let text = concat!(
            "password=\u{00a0}nbspace-password\n",
            "Authorization:\u{00a0}Basic unicode-credential\r\n",
            "secret=\"double-first\r\ndouble-second\"\r\n",
            "password='single-first\nsingle-second'\n",
            "error: build failed\n",
        );
        let out = redact(text);
        for secret in [
            "nbspace-password",
            "unicode-credential",
            "double-first",
            "double-second",
            "single-first",
            "single-second",
        ] {
            assert!(
                !out.contains(secret),
                "secret survived: {secret} in {out:?}"
            );
        }
        assert_eq!(out.matches('\n').count(), text.matches('\n').count());
        assert_eq!(out.matches("\r\n").count(), text.matches("\r\n").count());
        assert!(out.ends_with("error: build failed\n"));
    }

    #[test]
    fn streaming_redaction_masks_truncated_multiline_quoted_values() {
        let lines = [
            "secret=\"truncated-first\n",
            "double-second\"\r\n",
            "password='single-first\n",
            "single-second'\n",
            "error: build failed\r\n",
        ];
        let mut in_pem = false;
        let mut quoted_secret = None;
        let out: String = lines
            .iter()
            .map(|line| {
                redact_stream_line_with_quote_state(
                    line.as_bytes(),
                    &mut in_pem,
                    &mut quoted_secret,
                )
            })
            .collect();
        for secret in [
            "truncated-first",
            "double-second",
            "single-first",
            "single-second",
        ] {
            assert!(
                !out.contains(secret),
                "secret survived: {secret} in {out:?}"
            );
        }
        assert_eq!(
            out.matches('\n').count(),
            lines
                .iter()
                .map(|line| line.matches('\n').count())
                .sum::<usize>()
        );
        assert_eq!(out.matches("\r\n").count(), 2);
        assert!(out.ends_with("error: build failed\r\n"));
        assert_eq!(quoted_secret, None);
    }

    /// The carried quote state must come from the assignment left open at the
    /// end of the line, not the first assignment on it, and text before the
    /// open assignment still goes through the ordinary rules.
    #[test]
    fn streaming_redaction_carries_a_quote_opened_after_a_closed_assignment() {
        let stream = |lines: &[&str]| {
            let mut in_pem = false;
            let mut quoted_secret = None;
            let out: String = lines
                .iter()
                .map(|line| {
                    redact_stream_line_with_quote_state(
                        line.as_bytes(),
                        &mut in_pem,
                        &mut quoted_secret,
                    )
                })
                .collect();
            (out, quoted_secret)
        };

        let (out, state) = stream(&[
            "token=\"closed-value\" password=\"open-first\n",
            "open-second\"\n",
            "error: build failed\n",
        ]);
        for secret in ["closed-value", "open-first", "open-second"] {
            assert!(
                !out.contains(secret),
                "secret survived: {secret} in {out:?}"
            );
        }
        assert!(out.ends_with("error: build failed\n"), "{out:?}");
        assert_eq!(state, None);

        // A value that closes and is followed by a second open assignment.
        let (out, state) = stream(&[
            "secret='one-first\n",
            "one-second' api_key=\"two-first\n",
            "two-second\" done\n",
        ]);
        for secret in ["one-first", "one-second", "two-first", "two-second"] {
            assert!(
                !out.contains(secret),
                "secret survived: {secret} in {out:?}"
            );
        }
        assert!(out.ends_with(" done\n"), "{out:?}");
        assert_eq!(state, None);

        // The prefix of a line that opens a quoted value is still redacted,
        // and the opening quote is emitted once.
        let (out, state) = stream(&["Authorization: Bearer prefix-credential secret=\"open\n"]);
        assert!(!out.contains("prefix-credential"), "{out:?}");
        assert!(
            out.ends_with(&format!("secret=\"{REDACTION_MARKER}\n")),
            "{out:?}"
        );
        assert_eq!(state, Some('"'));
    }

    #[test]
    fn redacts_url_passwords_for_any_scheme() {
        for (text, secret) in [
            (
                "DATABASE_URL=postgres://app:db-pass-1@db.example.test:5432/app\n",
                "db-pass-1",
            ),
            (
                "connecting to redis://:redis-pass-2@cache.example.test:6379/0\n",
                "redis-pass-2",
            ),
            (
                "amqps://guest:mq-pass-3@mq.example.test/vhost\n",
                "mq-pass-3",
            ),
            (
                "clone https://:empty-user-pass@example.test/r.git\n",
                "empty-user-pass",
            ),
        ] {
            let out = redact(text);
            assert!(!out.contains(secret), "{text:?} -> {out:?}");
            assert!(out.contains(REDACTION_MARKER), "{out:?}");
            assert!(out.contains("example.test"), "{out:?}");
            assert_eq!(contains_known_credential(text), Some("url credentials"));
        }
        // A port, a path `@`, a bare user name, or an `@` in a query or
        // fragment is not a URL password.
        for text in [
            "GET http://localhost:8080/users/a@b\n",
            "git clone ssh://git@example.test/o/r.git\n",
            "ratio 3:4 @ 60fps, see std::fmt::Display\n",
            "wss://socket.example.test:443?user=alice@example.test\n",
            "https://socket.example.test:443?user=alice@example.test\n",
            "https://socket.example.test:443#user=alice@example.test\n",
        ] {
            assert_eq!(redact(text), text);
            assert_eq!(contains_known_credential(text), None, "{text:?}");
        }
    }

    #[test]
    fn streaming_redaction_carries_quoted_state_across_successive_assignments() {
        let mut input =
            String::from("password=\"first\" token=\"second\nSYNTHETIC_CONTINUATION\"\n");
        for line in 0..1_999 {
            input.push_str(&format!("ordinary line {line}\n"));
        }
        let mut in_pem = false;
        let mut quoted_secret = None;
        let streamed: String = input
            .split_inclusive('\n')
            .map(|line| {
                redact_stream_line_with_quote_state(
                    line.as_bytes(),
                    &mut in_pem,
                    &mut quoted_secret,
                )
            })
            .collect();
        assert!(!streamed.contains("SYNTHETIC_CONTINUATION"), "{streamed}");
        assert_eq!(quoted_secret, None);

        let (tail, truncated) = bounded_tail(&streamed, 2_000, usize::MAX);
        assert!(truncated);
        assert_eq!(tail.lines().count(), 2_000);
        let cached = redact(&tail);
        assert!(!cached.contains("SYNTHETIC_CONTINUATION"), "{cached}");
        assert!(cached.contains("ordinary line 1998"));
    }

    #[test]
    fn unterminated_quoted_secret_is_masked_to_end_of_line() {
        for (text, value) in [
            ("secret=\"abc\nnext line\n", "abc"),
            ("api_key='xyz\nnext line\n", "xyz"),
            ("PASSWORD: \"hunter2\r\nnext line\r\n", "hunter2"),
            // A closing quote on a later line is a closed multiline value:
            // see closed_multiline_quoted_secrets_are_masked_through_the_closing_quote.
        ] {
            let out = redact(text);
            assert!(!out.contains(value), "{text:?} -> {out:?}");
            assert!(out.contains(REDACTION_MARKER), "{out:?}");
            assert!(out.contains("next line"), "{out:?}");
            assert_eq!(out.lines().count(), text.lines().count(), "{out:?}");
            assert_eq!(out.matches("\r\n").count(), text.matches("\r\n").count());

            let mut in_pem = false;
            let streamed = text
                .split_inclusive('\n')
                .map(|line| redact_stream_line(line.as_bytes(), &mut in_pem))
                .collect::<String>();
            assert!(!streamed.contains(value), "{text:?} -> {streamed:?}");
        }
        // A row cached under the previous rules is re-redacted on read.
        let cached = CiLogEntry {
            text: "secret=\"abc\nnext line\n".into(),
            policy_version: 2,
            ..CiLogEntry::default()
        }
        .revalidated();
        assert!(!cached.text.contains("abc"), "{:?}", cached.text);
        assert_eq!(cached.policy_version, REDACTION_POLICY_VERSION);
        // Terminated quoted values on one line are unchanged in behaviour.
        assert_eq!(
            redact("token=\"abc\" tail"),
            format!("token=\"{REDACTION_MARKER}\" tail")
        );
    }

    #[test]
    fn closed_multiline_quoted_secrets_are_masked_through_the_closing_quote() {
        for (text, fragments) in [
            (
                "secret=\"first-fragment\ncontinued-fragment\" ordinary text\n",
                ["first-fragment", "continued-fragment"],
            ),
            (
                "password='first-single\ncontinued-single' ordinary text\n",
                ["first-single", "continued-single"],
            ),
        ] {
            let out = redact(text);
            for fragment in fragments {
                assert!(!out.contains(fragment), "{text:?} -> {out:?}");
            }
            assert!(out.contains("ordinary text"), "{out:?}");
            assert!(out.contains(REDACTION_MARKER), "{out:?}");
        }
    }

    #[test]
    fn streaming_pem_state_redacts_body_before_tail_eviction() {
        let mut in_pem = false;
        let lines = [
            b"old diagnostic\n".as_slice(),
            b"-----BEGIN PRIVATE KEY-----\n".as_slice(),
            b"SYNTHETIC_PRIVATE_KEY_BODY\n".as_slice(),
            b"-----END PRIVATE KEY-----\n".as_slice(),
            b"ordinary failure\n".as_slice(),
        ];
        let redacted = lines
            .iter()
            .map(|line| redact_stream_line(line, &mut in_pem))
            .collect::<String>();
        let (tail, _) = bounded_tail(&redacted, 2, 256);
        assert!(!tail.contains("SYNTHETIC_PRIVATE_KEY_BODY"));
        assert!(tail.contains("ordinary failure"));
        assert!(tail.contains(REDACTION_MARKER));
    }

    #[test]
    fn provider_prefixed_pem_is_redacted_in_batch_and_streaming_paths() {
        let text = concat!(
            "build\tstep\t2024-01-01T00:00:00.0000000Z -----BEGIN OPENSSH PRIVATE KEY-----\n",
            "SYNTHETICKEYBODY\n",
            "build\tstep\t2024-01-01T00:00:01.0000000Z -----END OPENSSH PRIVATE KEY-----\n",
            "ordinary failure diagnostic\n",
        );
        let batch = redact(text);
        assert!(!batch.contains("SYNTHETICKEYBODY"));
        assert!(batch.contains("ordinary failure diagnostic"));

        let mut in_pem = false;
        let streamed = text
            .split_inclusive('\n')
            .map(|line| redact_stream_line(line.as_bytes(), &mut in_pem))
            .collect::<String>();
        assert!(!streamed.contains("SYNTHETICKEYBODY"));
        assert!(streamed.contains("ordinary failure diagnostic"));
        assert!(!in_pem);
    }

    #[test]
    fn end_before_begin_on_one_line_keeps_later_pem_open() {
        let text = concat!(
            "-----END A----- -----BEGIN B-----\n",
            "SYNTHETIC_KEY_MATERIAL\n",
            "-----END B-----\n",
            "ordinary diagnostic\n",
        );
        let batch = redact(text);
        assert!(!batch.contains("SYNTHETIC_KEY_MATERIAL"));
        assert!(batch.contains("ordinary diagnostic"));

        let mut in_pem = false;
        let streamed = text
            .split_inclusive('\n')
            .map(|line| redact_stream_line(line.as_bytes(), &mut in_pem))
            .collect::<String>();
        assert!(!streamed.contains("SYNTHETIC_KEY_MATERIAL"));
        assert!(streamed.contains("ordinary diagnostic"));
        assert!(!in_pem);
    }

    #[test]
    fn unmatched_pem_end_redacts_unknown_prefix_conservatively() {
        let text =
            "SYNTHETIC_UNKNOWN_PREFIX_SECRET\n-----END PRIVATE KEY-----\nuseful diagnostic\n";
        let redacted = redact(text);
        assert!(!redacted.contains("SYNTHETIC_UNKNOWN_PREFIX_SECRET"));
        assert!(redacted.contains("useful diagnostic"));
    }

    #[test]
    fn streaming_redaction_handles_invalid_utf8_and_crlf_pem() {
        let mut in_pem = false;
        assert_eq!(
            redact_stream_line(b"\xff\xfe\n", &mut in_pem),
            format!("{REDACTION_MARKER}\n")
        );
        for line in ["-----BEGIN X-----\r\n", "body\r\n", "-----END X-----\r\n"] {
            assert_eq!(
                redact_stream_line(line.as_bytes(), &mut in_pem),
                format!("{REDACTION_MARKER}\r\n")
            );
        }
        assert!(!in_pem);
        assert_eq!(
            redact_stream_line(b"ordinary\r\n", &mut in_pem),
            "ordinary\r\n"
        );
    }

    #[test]
    fn tracked_stream_redaction_reports_the_last_pem_marker() {
        let mut in_pem = false;
        let (ordinary, marker) = redact_stream_line_tracked(b"ordinary\n", &mut in_pem);
        assert_eq!(ordinary, "ordinary\n");
        assert_eq!(marker, None);

        let (begin, marker) = redact_stream_line_tracked(b"-----BEGIN X-----\r\n", &mut in_pem);
        assert_eq!(begin, format!("{REDACTION_MARKER}\r\n"));
        assert_eq!(marker, Some(true));

        let (end, marker) = redact_stream_line_tracked(b"-----END X-----\r\n", &mut in_pem);
        assert_eq!(end, format!("{REDACTION_MARKER}\r\n"));
        assert_eq!(marker, Some(false));
        assert!(!in_pem);

        let (invalid, marker) = redact_stream_line_tracked(b"\xff\n", &mut in_pem);
        assert_eq!(invalid, format!("{REDACTION_MARKER}\n"));
        assert_eq!(marker, None);
    }

    #[test]
    fn retained_unmatched_end_redaction_preserves_line_endings_and_bytes() {
        let mut lines = VecDeque::from([
            "crlf\r\n".to_owned(),
            "lf\n".to_owned(),
            "cr\r".to_owned(),
            "unterminated".to_owned(),
        ]);
        let mut kept_bytes = lines.iter().map(String::len).sum();
        let mut already_redacted = false;

        redact_retained_on_unmatched_end(&mut lines, &mut kept_bytes, &mut already_redacted);

        let expected = VecDeque::from([
            format!("{REDACTION_MARKER}\r\n"),
            format!("{REDACTION_MARKER}\n"),
            format!("{REDACTION_MARKER}\r"),
            REDACTION_MARKER.to_owned(),
        ]);
        assert_eq!(lines, expected);
        assert_eq!(kept_bytes, lines.iter().map(String::len).sum::<usize>());
        assert!(already_redacted);

        let before = lines.clone();
        kept_bytes = 7;
        redact_retained_on_unmatched_end(&mut lines, &mut kept_bytes, &mut already_redacted);
        assert_eq!(lines, before);
        assert_eq!(kept_bytes, 7);
    }

    #[test]
    fn candidate_identity_includes_head_sha() {
        let a = CiLogCandidate {
            worktree: "w".into(),
            run_id: "r".into(),
            job_id: "j".into(),
            head_sha: "a".into(),
            context: String::new(),
            attempt: None,
        };
        let mut b = a.clone();
        b.head_sha = "b".into();
        assert!(!same_candidate(&a, &b));
    }

    #[test]
    fn cached_log_evidence_requires_a_known_equal_head() {
        let entry = CiLogEntry {
            head_sha: "sha".into(),
            ..Default::default()
        };
        assert!(cached_log_is_evidence_for(&entry, "sha", None));
        assert!(!cached_log_is_evidence_for(&entry, "", None));
        assert!(!cached_log_is_evidence_for(
            &CiLogEntry::default(),
            "sha",
            None
        ));
        assert!(!cached_log_is_evidence_for(
            &CiLogEntry::default(),
            "",
            None
        ));
        assert!(!cached_log_is_evidence_for(&entry, "other", None));
    }

    #[test]
    fn cached_log_context_matches_requires_the_exact_context() {
        let entry = CiLogEntry {
            context: "github:github.com/o/a".into(),
            ..Default::default()
        };
        assert!(cached_log_context_matches(
            &entry,
            Some("github:github.com/o/a")
        ));
        assert!(!cached_log_context_matches(
            &entry,
            Some("github:github.com/o/b")
        ));
        assert!(!cached_log_context_matches(&entry, None));
        let unknown = CiLogEntry::default();
        assert!(!cached_log_context_matches(&unknown, None));
        assert!(!cached_log_context_matches(&unknown, Some("")));
        assert!(!cached_log_context_matches(
            &unknown,
            Some("github:github.com/o/a")
        ));
    }

    #[test]
    fn whitespace_only_head_is_not_cached_log_evidence() {
        let entry = CiLogEntry {
            head_sha: "  \t".into(),
            ..Default::default()
        };
        assert!(!cached_log_is_evidence_for(&entry, "  \t", None));
    }

    #[test]
    fn job_finished_after_capture_is_not_evidence() {
        let entry = CiLogEntry {
            fetched_at: 100,
            head_sha: "sha".into(),
            ..Default::default()
        };
        assert!(cached_log_is_evidence_for(
            &entry,
            "sha",
            Some("1970-01-01T00:01:00Z")
        ));
        assert!(!cached_log_is_evidence_for(
            &entry,
            "sha",
            Some("1970-01-01T00:03:00Z")
        ));
        assert!(cached_log_is_evidence_for(&entry, "sha", Some("junk")));
        assert!(cached_log_is_evidence_for(&entry, "sha", None));
    }

    #[test]
    fn unknown_head_entries_are_not_cacheable() {
        assert!(!cacheable_log_entry(&CiLogEntry::default()));
        assert!(!cacheable_log_entry(&CiLogEntry {
            head_sha: "  \t".into(),
            ..Default::default()
        }));
        assert!(cacheable_log_entry(&CiLogEntry {
            head_sha: "sha".into(),
            ..Default::default()
        }));
    }

    #[test]
    fn constructor_bounds_hold_when_redaction_expands_input() {
        let input = (0..HARD_MAX_LOG_LINES)
            .map(|line| {
                if line + 1 == HARD_MAX_LOG_LINES {
                    "token=a padding_padding_padding_padding latest\n".to_string()
                } else {
                    "token=a padding_padding_padding_padding\n".to_string()
                }
            })
            .collect::<String>();
        let entry = CiLogEntry::new(
            "/wt",
            "run",
            "job",
            "test",
            &input,
            HARD_MAX_LOG_LINES,
            HARD_MAX_LOG_BYTES,
            1,
        );

        assert!(entry.truncated);
        assert!(entry.redacted);
        assert!(entry.text.len() <= HARD_MAX_LOG_BYTES);
        assert!(entry.text.lines().count() <= HARD_MAX_LOG_LINES);
        assert!(!entry.text.contains("token=a"));
        assert!(entry.text.ends_with("latest\n"));
    }

    fn pr_repair_entry(
        head_sha: &str,
        run_id: &str,
        job_id: &str,
        job_name: &str,
        text: &str,
        fetched_at: i64,
    ) -> CiLogEntry {
        CiLogEntry {
            worktree: "/w/feat".into(),
            run_id: run_id.into(),
            job_id: job_id.into(),
            job_name: job_name.into(),
            text: text.into(),
            head_sha: head_sha.into(),
            fetched_at,
            ..Default::default()
        }
    }

    #[test]
    fn pr_repair_excerpt_keeps_only_entries_for_the_head() {
        let entries = [
            pr_repair_entry("old", "1", "1", "old", "old log", 2),
            pr_repair_entry("abc", "2", "2", "current", "current log", 1),
        ];
        let excerpt = pr_repair_excerpt(&entries, "abc", 1024).unwrap();
        assert!(excerpt.contains("current log"));
        assert!(!excerpt.contains("old log"));
    }

    #[test]
    fn pr_repair_excerpt_uses_only_the_latest_attempt_for_each_job() {
        let entries = [
            pr_repair_entry("abc", "run", "job", "tests", "old attempt failure", 20),
            CiLogEntry {
                attempt: Some(1),
                ..pr_repair_entry("abc", "run", "job", "tests", "old attempt failure", 20)
            },
            CiLogEntry {
                attempt: Some(2),
                ..pr_repair_entry("abc", "run", "job", "tests", "current attempt failure", 10)
            },
        ];
        let excerpt = pr_repair_excerpt(&entries, "abc", 1024).unwrap();
        assert!(excerpt.contains("current attempt failure"));
        assert!(!excerpt.contains("old attempt failure"));
        assert_eq!(excerpt.matches("--- job tests").count(), 1);
    }

    #[test]
    fn pr_repair_excerpt_is_none_without_head_evidence() {
        let entry = pr_repair_entry("abc", "1", "1", "test", "log", 1);
        assert_eq!(
            pr_repair_excerpt(std::slice::from_ref(&entry), "", 1024),
            None
        );
        assert_eq!(
            pr_repair_excerpt(std::slice::from_ref(&entry), "  \n", 1024),
            None
        );
        assert_eq!(pr_repair_excerpt(&[entry], "other", 1024), None);
        let blank = pr_repair_entry("abc", "1", "1", "test", " \n", 1);
        assert_eq!(pr_repair_excerpt(&[blank], "abc", 1024), None);
    }

    #[test]
    fn pr_repair_excerpt_re_redacts_cached_text() {
        let token = format!("ghp_{}", "a".repeat(36));
        let text = format!("token {token}\n");
        let entry = pr_repair_entry("abc", "1", "1", "test", &text, 1);
        let excerpt = pr_repair_excerpt(&[entry], "abc", 1024).unwrap();
        assert!(excerpt.contains(REDACTION_MARKER));
        assert!(!excerpt.contains(&token));
    }

    #[test]
    fn pr_repair_excerpt_windows_each_job_within_the_budget() {
        let text = (0..500)
            .map(|line| {
                if line == 250 {
                    "error: boom\n".to_owned()
                } else {
                    format!("line {line}\n")
                }
            })
            .collect::<String>();
        let entry = pr_repair_entry("abc", "1", "1", "tést", &text, 1);
        let excerpt = pr_repair_excerpt(&[entry], "abc", 2048).unwrap();
        assert!(excerpt.len() <= 2048);
        assert!(excerpt.contains("error: boom"));
        assert!(excerpt.contains(EARLIER_OMITTED));

        let unicode = pr_repair_entry("abc", "2", "2", "界", "ééééé", 2);
        let clipped = pr_repair_excerpt(&[unicode], "abc", 33).unwrap();
        assert!(
            clipped.len() <= 33,
            "multi-byte text must fit the byte budget"
        );
    }

    #[test]
    fn pr_repair_excerpt_orders_newest_first_then_run_and_job() {
        let entries = [
            pr_repair_entry("abc", "b", "z", "tie-later-job", "z", 10),
            pr_repair_entry("abc", "a", "b", "tie-earlier-run", "a", 10),
            pr_repair_entry("abc", "a", "a", "tie-earlier-job", "a", 10),
            pr_repair_entry("abc", "new", "1", "newest", "new", 20),
        ];
        let excerpt = pr_repair_excerpt(&entries, "abc", 2048).unwrap();
        let newest = excerpt.find("job newest").unwrap();
        let run_a_job_a = excerpt.find("job tie-earlier-job").unwrap();
        let run_a_job_b = excerpt.find("job tie-earlier-run").unwrap();
        let run_b_job_z = excerpt.find("job tie-later-job").unwrap();
        assert!(newest < run_a_job_a && run_a_job_a < run_a_job_b && run_a_job_b < run_b_job_z);
    }

    #[test]
    fn pr_repair_excerpt_stops_when_the_next_heading_does_not_fit() {
        let first = pr_repair_entry("abc", "1", "1", "first", "body\n", 2);
        let first_chunk = pr_repair_excerpt(std::slice::from_ref(&first), "abc", 1024).unwrap();
        let second = pr_repair_entry("abc", "2", "2", "second", "body\n", 1);
        let excerpt = pr_repair_excerpt(&[first, second], "abc", first_chunk.len() + 3).unwrap();
        assert!(excerpt.contains("job first"));
        assert!(!excerpt.contains("job second"));
    }
}
