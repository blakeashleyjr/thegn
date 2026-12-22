//! Structured report and progress-note validation + status digest — pure policy,
//! no I/O, no substrates (the crate-boundary gate and the 95% coverage gate both
//! apply — test every function).

use crate::issue::{AgentDispatch, DispatchNote};
use std::collections::HashMap;
use std::fmt;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

// --- text validation --------------------------------------------------------

/// The hard cap on a worker's structured report, in chars. Anything bigger
/// belongs in the artifact file (git is the source of truth).
pub const REPORT_MAX_CHARS: usize = 16_384;

/// The hard cap on a single progress note.
pub const NOTE_MAX_CHARS: usize = 4_096;

/// THE-243: worker/CLI progress notes are limited per dispatch row; internal
/// audit notes use a reserved lane and are not subject to these ceilings.
pub const NOTE_MAX_PER_ROW: usize = 2_000;
/// Worker/CLI per-row write-rate ceiling (sliding 60 s window). The internal
/// `append_dispatch_note` audit lane is exempt.
pub const NOTE_MAX_PER_MINUTE: usize = 120;
/// THE-243: maximum UTF-8 text bytes in the worker/CLI note lane for one row.
pub const NOTE_MAX_BYTES_PER_ROW: usize = 2 * 1024 * 1024;

/// Unicode format characters that can change the apparent order or shape of
/// text without changing its stored logical order.
pub fn is_format_control(c: char) -> bool {
    crate::terminal_text::is_format(c)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchTextClass {
    Control,
    Format,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchTextRejected {
    pub field: &'static str,
    pub class: DispatchTextClass,
    pub at: usize,
}

impl fmt::Display for DispatchTextRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let class = match self.class {
            DispatchTextClass::Control => "terminal control",
            DispatchTextClass::Format => "Unicode format",
        };
        write!(
            f,
            "dispatch {} contains a {class} character at character {}",
            self.field, self.at
        )
    }
}

impl std::error::Error for DispatchTextRejected {}

/// Reject terminal controls and Unicode format characters in persisted dispatch identity fields.
pub fn dispatch_text_field(field: &'static str, value: &str) -> Result<(), DispatchTextRejected> {
    for (at, c) in value.chars().enumerate() {
        let class = if c.is_control() {
            Some(DispatchTextClass::Control)
        } else if is_format_control(c) {
            Some(DispatchTextClass::Format)
        } else {
            None
        };
        if let Some(class) = class {
            return Err(DispatchTextRejected { field, class, at });
        }
    }
    Ok(())
}

/// Render untrusted text as a single terminal-safe cell while preserving its
/// scalar positions for diagnostics.
pub fn display_cell(s: &str) -> String {
    crate::terminal_text::display_text(s).into_owned()
}

/// Escape control and Unicode format characters inside the strings of a JSON
/// document produced by serde_json (compact or pretty). The returned document
/// parses to the same value; terminal-sensitive characters are represented
/// with lowercase `\u` escapes so they are never sent raw to a terminal, while
/// the layout whitespace between tokens is kept.
pub fn json_terminal_safe(json: &str) -> std::borrow::Cow<'_, str> {
    let mut output = None::<String>;
    let mut copied_until = 0;
    let mut in_string = false;
    let mut after_backslash = false;

    for (byte_index, c) in json.char_indices() {
        if in_string {
            if after_backslash {
                after_backslash = false;
            } else if c == '\\' {
                after_backslash = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
        }
        if in_string && crate::terminal_text::is_terminal_sensitive(c) {
            let escaped =
                output.get_or_insert_with(|| String::with_capacity(json.len().saturating_add(16)));
            escaped.push_str(&json[copied_until..byte_index]);
            let mut units = [0_u16; 2];
            for unit in c.encode_utf16(&mut units).iter().copied() {
                escaped.push_str("\\u");
                for shift in [12, 8, 4, 0] {
                    let nibble = ((unit >> shift) & 0x0f) as u8;
                    escaped.push(char::from(match nibble {
                        0..=9 => b'0' + nibble,
                        _ => b'a' + nibble - 10,
                    }));
                }
            }
            copied_until = byte_index + c.len_utf8();
        }
    }

    match output {
        Some(mut escaped) => {
            escaped.push_str(&json[copied_until..]);
            std::borrow::Cow::Owned(escaped)
        }
        None => std::borrow::Cow::Borrowed(json),
    }
}

/// Render untrusted text into a terminal cell with a fixed display width.
/// Controls and format characters are replaced, leading zero-width characters
/// are dropped, and truncation reserves one column for an ellipsis.
/// Grapheme clusters are measured and kept whole (a ZWJ emoji sequence is
/// the width the terminal draws, not the sum of its parts), and the output is
/// byte-bounded so an unbounded zero-width run cannot inflate a cell.
pub fn display_fit(s: &str, cells: usize) -> String {
    if cells == 0 {
        return String::new();
    }
    let clipped = display_clip_meta(s, cells);
    let mut output = clipped.text;
    let shown_cells = UnicodeWidthStr::width(output.as_str());
    output.push_str(&" ".repeat(cells.saturating_sub(shown_cells)));
    output
}

/// A clipped display cell plus how many columns it occupies and whether it was cut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayClipMeta {
    pub text: String,
    pub shown_cells: usize,
    pub truncated: bool,
}

/// Render untrusted text clipped to at most `cells` display columns and report
/// how much of the rendered cell was shown. Grapheme clusters are the unit of
/// clipping, so a combining run or an emoji sequence is never cut in half.
pub fn display_clip_meta(s: &str, cells: usize) -> DisplayClipMeta {
    if cells == 0 {
        return DisplayClipMeta {
            text: String::new(),
            shown_cells: 0,
            truncated: !s.is_empty(),
        };
    }

    let safe = display_cell(s);
    let mut clusters = Vec::new();
    let mut width = 0;
    let byte_budget = cells.saturating_mul(16);
    let mut bytes: usize = 0;
    let mut truncated = false;

    for cluster in safe.graphemes(true) {
        let cluster_width = UnicodeWidthStr::width(cluster);
        if clusters.is_empty() && cluster_width == 0 {
            continue;
        }
        if width + cluster_width > cells || bytes.saturating_add(cluster.len()) > byte_budget {
            truncated = true;
            break;
        }
        clusters.push(cluster);
        width += cluster_width;
        bytes += cluster.len();
    }

    if !truncated {
        return DisplayClipMeta {
            text: clusters.concat(),
            shown_cells: width,
            truncated: false,
        };
    }

    while width + 1 > cells
        && let Some(last) = clusters.pop()
    {
        width -= UnicodeWidthStr::width(last);
    }
    while clusters
        .last()
        .is_some_and(|cluster| cluster.chars().all(char::is_whitespace))
    {
        clusters.pop();
    }
    clusters.push("…");
    let text = clusters.concat();
    DisplayClipMeta {
        shown_cells: UnicodeWidthStr::width(text.as_str()),
        text,
        truncated: true,
    }
}

/// Render untrusted text clipped to at most `cells` display columns.
/// Controls and format characters are replaced, leading zero-width characters
/// are dropped, and a truncated value ends in an ellipsis without padding.
pub fn display_clip(s: &str, cells: usize) -> String {
    display_clip_meta(s, cells).text
}

/// A report that cannot be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportError {
    Empty,
    TooLong { len: usize },
}

impl fmt::Display for ReportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReportError::Empty => f.write_str("report must not be empty"),
            ReportError::TooLong { len } => write!(
                f,
                "report is {len} chars, max {REPORT_MAX_CHARS} — put the full artifact \
                 in git and keep the report under the cap"
            ),
        }
    }
}

impl std::error::Error for ReportError {}

/// A progress note that cannot be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteError {
    Empty,
    TooLong { len: usize },
}

impl fmt::Display for NoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NoteError::Empty => f.write_str("note must not be empty"),
            NoteError::TooLong { len } => write!(f, "note is {len} chars, max {NOTE_MAX_CHARS}"),
        }
    }
}

impl std::error::Error for NoteError {}

/// Encode hostile characters visibly, then trim and validate a multiline
/// report. LF is preserved, CRLF is normalized, tabs become spaces, a trailing
/// CR is dropped, and other controls or format characters become U+FFFD.
/// Hostile characters are never silently removed. Returns an error on empty
/// or over-cap text.
pub fn report_text(text: &str) -> Result<String, ReportError> {
    let t = encode_hostile(text, true);
    if !t.chars().any(|c| !c.is_whitespace() && c != '\u{fffd}') {
        return Err(ReportError::Empty);
    }
    let t = t.trim();
    let len = t.chars().count();
    if len > REPORT_MAX_CHARS {
        return Err(ReportError::TooLong { len });
    }
    Ok(t.to_string())
}

/// Encode hostile characters visibly, then trim and validate a single-line
/// progress note. LF, CR, and tabs become spaces; a trailing CR is dropped;
/// other controls or format characters become U+FFFD. Hostile characters are
/// never silently removed. Returns an error on empty or over-cap text.
pub fn note_text(text: &str) -> Result<String, NoteError> {
    let t = encode_hostile(text, false);
    if !t.chars().any(|c| !c.is_whitespace() && c != '\u{fffd}') {
        return Err(NoteError::Empty);
    }
    let t = t.trim();
    let len = t.chars().count();
    if len > NOTE_MAX_CHARS {
        return Err(NoteError::TooLong { len });
    }
    Ok(t.to_string())
}

fn encode_hostile(text: &str, multiline: bool) -> String {
    let mut chars = text.chars().peekable();
    let mut encoded = String::with_capacity(text.len());
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') || chars.peek().is_none() {
                continue;
            }
            encoded.push(if multiline { '\u{fffd}' } else { ' ' });
        } else if c == '\n' {
            encoded.push(if multiline { '\n' } else { ' ' });
        } else if c == '\t' {
            encoded.push(' ');
        } else if c.is_control() || is_format_control(c) {
            encoded.push('\u{fffd}');
        } else {
            encoded.push(c);
        }
    }
    encoded
}

// --- verdict ----------------------------------------------------------------

/// What a stage worker's report *concluded*, as distinct from what happened to
/// its row.
///
/// `status` and verdict are independent axes that the roster collapsed into
/// one field, and both became unreadable as a result. Measured over a 469-row
/// run: three rows sat at `failed` whose reports read "PASS; ready for the
/// merge queue", and sixteen sat at `done` carrying a REVISE. So "the worker
/// broke", "the reviewer asked for changes" and "the bookkeeping lost the row"
/// were indistinguishable without opening the artifact — which is the read the
/// report exists to save.
///
/// Deliberately **derived, never stored.** A column would need a schema bump,
/// and the enum-ladder collision that costs is the single most repeated merge
/// conflict in this repo's queue; worse, a stored copy can disagree with the
/// report it came from. The report is the source of truth and this is a pure
/// read of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// Ready to advance — the stage says its work stands.
    Pass,
    /// The stage worked and is asking for changes. NOT a failure: a REVISE is
    /// a review doing its job.
    Revise,
    /// The stage ran and concluded the work is not sound.
    Fail,
    /// The stage could not run at all (environment, not code).
    Blocked,
    /// No report, or a report that states no verdict.
    None,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Revise => "revise",
            Verdict::Fail => "fail",
            Verdict::Blocked => "blocked",
            Verdict::None => "none",
        }
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Read the verdict out of a report's opening words.
///
/// Workers are told to lead with the verdict and overwhelmingly do, but the
/// shapes vary in practice — `PASS`, `PASS (ready for the merge queue)`,
/// `verdict: done`, `done; commits: …`, `REVISE; …`, `PASSED`, `**PASS**`,
/// `Verdict - PASS`. Leading markdown emphasis (`*`, `_`, `` ` ``) and a
/// `verdict` lead-in separated by `:` or a dash are ignored; the
/// accepted tokens are `pass`, `passed`, `approved`, `done`, `complete`,
/// `revise`, `fail`, `failed` and `blocked`. Only the FIRST line is
/// considered, and only its leading token: a report body that merely discusses
/// a failure ("no remaining blocking defect was found") must never read as one.
pub fn verdict_of(report: Option<&str>) -> Verdict {
    let Some(line) = report
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .and_then(|r| r.lines().find(|l| !l.trim().is_empty()))
    else {
        return Verdict::None;
    };
    // Strip markdown emphasis and a `verdict` lead-in (`verdict:`,
    // `Verdict - `, `**Verdict:**`), then take the first word, unpunctuated.
    const EMPHASIS: &[char] = &['*', '_', '`'];
    let line = line.trim().trim_start_matches(EMPHASIS);
    let rest = match line.get(..7) {
        Some(head) if head.eq_ignore_ascii_case("verdict") => {
            let after = &line[7..];
            let after_label = after.trim_start_matches(EMPHASIS).trim_start();
            let delimiter = after_label
                .chars()
                .next()
                .filter(|c| matches!(c, ':' | '-' | '–' | '—'));
            if delimiter.is_some() {
                after_label[delimiter.map_or(0, char::len_utf8)..].trim_start()
            } else {
                // `verdicts`/`verdicted` and prose such as `Verdict passed`
                // are not labels: whitespace alone is not a delimiter.
                line
            }
        }
        _ => line,
    };
    let rest = rest.trim_start_matches(EMPHASIS).trim_start();
    let token: String = rest
        .chars()
        .take_while(|c| c.is_alphabetic())
        .collect::<String>()
        .to_ascii_lowercase();
    match token.as_str() {
        "pass" | "passed" | "approved" | "done" | "complete" => Verdict::Pass,
        "revise" => Verdict::Revise,
        "fail" | "failed" => Verdict::Fail,
        "blocked" => Verdict::Blocked,
        _ => Verdict::None,
    }
}

/// Does this row's recorded outcome contradict what its own report says?
///
/// The reconciliation a supervisor otherwise performs by eye. `true` means the
/// pair is worth a human's attention: a row parked at `failed` whose report
/// says PASS is either a bookkeeping loss (the work is fine and the row lies)
/// or a worker overclaiming — both matter, and neither is visible from `status`
/// alone.
pub fn verdict_disagrees_with_status(
    status: crate::issue::AgentDispatchStatus,
    v: Verdict,
) -> bool {
    use crate::issue::AgentDispatchStatus as S;
    matches!(
        (status, v),
        // A closed-as-broken row whose worker said the work stands.
        (S::Failed | S::Abandoned, Verdict::Pass)
            // ...and the inverse: a row closed as good over its own objection.
            | (S::Done, Verdict::Fail | Verdict::Blocked)
    )
}

/// The `gate:` line a stage worker is asked to include when it reports PASS —
/// the queue-boundary suite it ran, and what came back.
///
/// Shape (anywhere in the report, its own line):
///
/// ```text
/// gate: cargo nextest run --workspace -- 7676 passed, 24 skipped
/// ```
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GateEvidence {
    /// Everything after `gate:` — the command and its result, verbatim.
    pub cited: String,
}

/// Read the `gate:` line out of a report, if it has one.
///
/// Deliberately a STRUCTURED line rather than prose sniffing. The obvious
/// heuristic — look for "N passed" — is wrong on the exact report that motivated
/// this: row 468 stated "Not verified: the full workspace test suite" and, in
/// the same breath, listed scoped runs reading "(2 passed)" and "(22 passed)".
/// A prose match would have read that as gate evidence and blessed the very
/// report that admits it has none. So the worker states it explicitly or it
/// does not count.
///
/// The first meaningful `gate:` line is returned, but any `gate:` line whose
/// result records an explicit failure vetoes the report: a later scoped
/// success cannot erase a failed gate the same report admits to.
pub fn gate_evidence(report: &str) -> Option<GateEvidence> {
    let mut evidence = None;
    for l in report.lines() {
        let t = l.trim();
        let Some(rest) = t
            .strip_prefix("gate:")
            .or_else(|| t.strip_prefix("Gate:"))
            .or_else(|| t.strip_prefix("GATE:"))
        else {
            continue;
        };
        let cited = rest.trim();
        if gate_citation_records_failure(cited) {
            return None;
        }
        if evidence.is_none() && meaningful_gate_citation(cited) {
            evidence = Some(GateEvidence {
                cited: cited.to_string(),
            });
        }
    }
    evidence
}

/// The non-overlapping command/result separator spans of a lowercased
/// citation, or `None` when two separators overlap (for example `-- —`
/// sharing a space). A line with overlapping delimiters cannot be split
/// reliably into a command and a result.
fn gate_separator_spans(lower: &str) -> Option<Vec<(usize, usize)>> {
    let mut split = Vec::new();
    for sep in [" -- ", " — "] {
        for (at, _) in lower.match_indices(sep) {
            split.push((at, sep.len()));
        }
    }
    split.sort_unstable_by_key(|(at, _)| *at);
    if split
        .windows(2)
        .any(|pair| pair[0].0 + pair[0].1 > pair[1].0)
    {
        return None;
    }
    Some(split)
}

/// Whether a citation records an explicit failure after its first
/// command/result separator. Text before the first separator is the command,
/// whose words (`cargo test failure_modes`) are not a result.
fn gate_citation_records_failure(cited: &str) -> bool {
    let lower = cited.to_ascii_lowercase();
    let Some(split) = gate_separator_spans(&lower) else {
        // Malformed overlapping delimiters still cannot launder a failure.
        let start = [" -- ", " — "]
            .iter()
            .filter_map(|sep| lower.find(sep).map(|at| at + sep.len()))
            .min();
        return start.is_some_and(|start| is_explicit_gate_failure(&lower[start..]));
    };
    if split.is_empty() {
        return is_explicit_gate_failure(&lower);
    }
    split.iter().enumerate().any(|(i, (at, separator_len))| {
        let start = at + separator_len;
        let end = split
            .get(i + 1)
            .map_or(lower.len(), |(next_at, _)| *next_at);
        start <= end && is_explicit_gate_failure(&lower[start..end])
    })
}

/// A gate citation must record a successful result, not merely occupy the
/// structured slot. This remains deliberately format-light because different
/// repositories use different runners, but rejects the dangerous vacuous
/// forms (`gate: not run`, a command with no result, or an explicit failure).
fn meaningful_gate_citation(cited: &str) -> bool {
    let lower = cited.to_ascii_lowercase();
    // The documented wire shape separates the command from a machine-shaped
    // result. Free prose containing a positive word ("trust me, passed") is
    // not evidence: there is no command/result boundary to audit. The result
    // follows the LAST separator of either spelling, so a command that itself
    // contains ` -- ` (passing runner args) still splits at its result.
    let Some(split) = gate_separator_spans(&lower) else {
        return false;
    };
    let Some(&(last_separator, last_separator_len)) = split.last() else {
        return false;
    };
    // A later successful-looking suffix cannot erase a failure explicitly
    // recorded after an earlier command/result boundary.
    if split.iter().enumerate().any(|(i, (at, separator_len))| {
        let Some((next_at, _)) = split.get(i + 1) else {
            return false;
        };
        is_explicit_gate_failure(&lower[*at + *separator_len..*next_at])
    }) {
        return false;
    }
    let command = &lower[..last_separator];
    let result = &lower[last_separator + last_separator_len..];
    if command.trim().is_empty() {
        return false;
    }
    let result = result.trim();
    if is_explicit_gate_failure(result) {
        return false;
    }
    let command_words: Vec<_> = command
        .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '/' | '.' | '-'))
        .filter(|word| !word.is_empty())
        .collect();
    let command_like = command_words.iter().any(|word| {
        matches!(
            *word,
            "cargo"
                | "nextest"
                | "just"
                | "make"
                | "nix"
                | "npm"
                | "pnpm"
                | "yarn"
                | "pytest"
                | "test"
                | "tests"
                | "check"
                | "lint"
                | "ci"
                | "gate"
                | "verify"
                | "validate"
                | "build"
        ) || word.contains('/')
            || word.ends_with(".sh")
    });
    if !command_like {
        return false;
    }
    if result == "exit 0" {
        return true;
    }
    let mut parts = result.split(',').map(str::trim);
    let passed = parts.next().and_then(|part| part.strip_suffix(" passed"));
    let Some(passed) = passed.and_then(|n| n.trim().parse::<u64>().ok()) else {
        return false;
    };
    if passed == 0 {
        return false;
    }
    parts.all(|part| {
        part.strip_suffix(" skipped")
            .and_then(|n| n.trim().parse::<u64>().ok())
            .is_some()
    })
}

fn is_explicit_gate_failure(result: &str) -> bool {
    let lower = result.to_ascii_lowercase();
    let result = lower.trim();
    if result == "red" {
        return true;
    }
    let words: Vec<&str> = result
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .collect();
    let has_word = |bad: &str| words.iter().any(|word| *word == bad);
    let has_phrase = |phrase: &[&str]| words.windows(phrase.len()).any(|window| window == phrase);
    has_word("failed")
        || has_word("failure")
        || has_phrase(&["not", "run"])
        || has_phrase(&["did", "not", "run"])
        || words.windows(2).any(|pair| {
            pair[0] == "exit"
                && pair[1]
                    .parse::<u64>()
                    .is_ok_and(|code| code != 0)
        })
}

/// A report claiming PASS while citing no gate result.
///
/// The review stage's contract already says a PASS requires a green full gate,
/// but that lived only in prompt prose and nothing checked it. Row 468 reported
/// its stage complete with "Not verified: the full workspace test suite", and
/// the review that followed caught a real bug the scoped suites had missed
/// (`loc_scan` exclusion patterns broken on absolute worktree paths). Prose is
/// not a precondition; this is the check.
pub fn pass_without_gate_evidence(report: &str) -> bool {
    verdict_of(Some(report)) == Verdict::Pass && gate_evidence(report).is_none()
}

// --- status digest ----------------------------------------------------------

/// One row's status snapshot — report, note count, and the most recent note
/// (if any within the since window). Designed so the CLI in chunk-2 prints or
/// JSONs it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StatusDigest {
    pub id: i64,
    pub status: String,
    pub stage: Option<String>,
    pub issue_id: String,
    pub report: Option<String>,
    pub note_count: usize,
    pub latest_note: Option<(i64, String)>,
}

/// Build one [`StatusDigest`] per row (roster order), carrying note counts
/// and latest notes computed over the `since_ms`-filtered notes map.
///
/// A note for a pruned row (one not in `rows`) is silently ignored — it
/// must not panic.
pub fn digest(
    rows: &[AgentDispatch],
    notes: &HashMap<i64, Vec<DispatchNote>>,
    since_ms: Option<i64>,
) -> Vec<StatusDigest> {
    rows.iter()
        .map(|r| {
            let row_notes = notes.get(&r.id);
            // Filter by since if requested, then sort by created_at
            let filtered: Vec<&DispatchNote> = if let Some(since) = since_ms {
                row_notes
                    .iter()
                    .flat_map(|ns| ns.iter().filter(move |n| n.created_at_ms > since))
                    .collect()
            } else {
                row_notes.iter().flat_map(|ns| ns.iter()).collect()
            };
            let note_count = filtered.len();
            let latest_note = filtered
                .into_iter()
                .max_by_key(|n| (n.created_at_ms, n.id))
                .map(|n| (n.id, n.text.clone()));
            StatusDigest {
                id: r.id,
                status: r.status.as_str().to_string(),
                stage: r.stage.clone(),
                issue_id: r.issue_id.clone(),
                report: r.report.clone(),
                note_count,
                latest_note,
            }
        })
        .collect()
}

// --- tests ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn json_terminal_safe_escapes_controls_and_format_characters_and_round_trips() {
        let value = serde_json::json!({"s": "a\u{9b}b\u{7f}c\u{202e}d\u{2028}e\u{200b}f\u{e0041}g é 界 😀"});
        let raw = serde_json::to_string(&value).unwrap();
        let safe = json_terminal_safe(&raw);

        assert!(
            safe.chars()
                .all(|c| !c.is_control() && !is_format_control(c))
        );
        for escape in [
            "\\u009b",
            "\\u007f",
            "\\u202e",
            "\\u2028",
            "\\u200b",
            "\\udb40\\udc41",
        ] {
            assert!(safe.contains(escape), "missing {escape} in {safe}");
        }
        assert!(
            safe.contains("é 界 😀"),
            "ordinary Unicode stays readable: {safe}"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&safe).unwrap(),
            value
        );
    }

    #[test]
    fn json_terminal_safe_leaves_clean_documents_borrowed() {
        let json = r#"{"s":"ASCII 日本語 😀"}"#;
        let safe = json_terminal_safe(json);
        assert!(matches!(safe, std::borrow::Cow::Borrowed(_)));
        assert_eq!(safe, json);
    }

    fn row(
        id: i64,
        issue: &str,
        stage: Option<&str>,
        status: &str,
        report: Option<&str>,
    ) -> AgentDispatch {
        use crate::issue::AgentDispatchStatus;
        AgentDispatch {
            id,
            issue_id: issue.to_string(),
            worktree_path: format!("/wt/{id}"),
            agent_name: "claude".to_string(),
            dispatched_at_ms: id,
            status: AgentDispatchStatus::parse(status),
            stage: stage.map(str::to_string),
            parent_id: None,
            session_id: None,
            artifact_path: None,
            note: None,
            chunk_path: None,
            report: report.map(str::to_string),
            exit_code: None,
            exited_at_ms: None,
        }
    }

    fn note(id: i64, dispatch_id: i64, created_at_ms: i64, text: &str) -> DispatchNote {
        DispatchNote {
            id,
            dispatch_id,
            created_at_ms,
            text: text.to_string(),
        }
    }

    // --- text validation ----------------------------------------------------

    #[test]
    fn report_text_trims_and_rejects_empty() {
        assert_eq!(report_text("  hi  ").unwrap(), "hi");
        assert_eq!(report_text("  "), Err(ReportError::Empty));
        assert_eq!(report_text(""), Err(ReportError::Empty));
        assert_eq!(
            report_text("\x1b[31mhi\x07\nthere\r"),
            Ok("\u{fffd}[31mhi\u{fffd}\nthere".into())
        );
    }

    #[test]
    fn report_text_visibly_encodes_unicode_format_controls() {
        assert_eq!(
            report_text("PASS\u{202e}LIAF\u{2028}x").unwrap(),
            "PASS\u{fffd}LIAF\u{fffd}x"
        );
    }

    #[test]
    fn report_text_rejects_over_cap() {
        let big = "x".repeat(16_385);
        assert_eq!(report_text(&big), Err(ReportError::TooLong { len: 16_385 }));
        // Exact cap is OK
        let exact = "x".repeat(16_384);
        assert_eq!(report_text(&exact).unwrap(), exact);
    }

    #[test]
    fn note_text_trims_and_rejects_empty() {
        assert_eq!(note_text("  hi  ").unwrap(), "hi");
        assert_eq!(note_text("  "), Err(NoteError::Empty));
        assert_eq!(note_text(""), Err(NoteError::Empty));
        assert_eq!(
            note_text("first\nsecond\x1b[2J"),
            Ok("first second\u{fffd}[2J".into())
        );
    }

    #[test]
    fn note_text_visibly_encodes_format_controls_and_rejects_format_only_input() {
        assert_eq!(
            note_text("ok\u{2066}\u{200b}").unwrap(),
            "ok\u{fffd}\u{fffd}"
        );
        assert_eq!(note_text("\u{202e}\u{2066}\u{200b}"), Err(NoteError::Empty));
    }

    #[test]
    fn report_text_visibly_encodes_hostile_characters() {
        let encoded = report_text("a\u{200f}b\u{2029}c\u{009b}d").unwrap();
        assert_eq!(encoded, "a\u{fffd}b\u{fffd}c\u{fffd}d");
        assert!(
            encoded
                .chars()
                .all(|c| !(is_format_control(c) || c.is_control() && c != '\n'))
        );
    }

    #[test]
    fn report_text_normalises_crlf_and_encodes_a_lone_cr() {
        assert_eq!(report_text("PASS\r\ngate: x\r").unwrap(), "PASS\ngate: x");
        assert_eq!(report_text("a\rb").unwrap(), "a\u{fffd}b");
        assert_eq!(report_text("a\tb").unwrap(), "a b");
    }

    #[test]
    fn note_text_is_single_line_and_visibly_encoded() {
        let encoded = note_text("a\nb\tc\rd\u{202e}e").unwrap();
        assert_eq!(encoded, "a b c d\u{fffd}e");
        assert!(!encoded.contains('\n'));
    }

    #[test]
    fn encoding_keeps_the_char_cap_exact() {
        let exact = format!("{}\u{202e}", "x".repeat(4_095));
        assert_eq!(note_text(&exact).unwrap().chars().count(), 4_096);

        let too_long = format!("{}\u{202e}", "x".repeat(4_096));
        assert_eq!(note_text(&too_long), Err(NoteError::TooLong { len: 4_097 }));
    }

    #[test]
    fn display_cell_replaces_controls_and_format_characters() {
        let shown = display_cell("a\x1b]52;c;ZQ==\x07b\u{202e}\nc");
        assert_eq!(shown, "a�]52;c;ZQ==�b��c");
        assert!(!shown.contains('\x1b'));
        assert!(!shown.contains('\x07'));
        assert!(!shown.contains('\u{202e}'));
        assert!(!shown.contains('\n'));
    }

    #[test]
    fn display_fit_pads_short_text_and_leaves_exact_fit_unmarked() {
        assert_eq!(display_fit("cat", 5), "cat  ");
        assert_eq!(display_fit("four", 4), "four");
    }

    #[test]
    fn display_fit_pads_based_on_the_whole_rendered_width() {
        let shown = display_fit("لا", 6);
        assert_eq!(UnicodeWidthStr::width(shown.as_str()), 6);
        assert!(shown.starts_with("لا"));
    }

    #[test]
    fn display_fit_truncates_to_the_requested_display_width() {
        let shown = display_fit("abcdefgh", 5);
        assert_eq!(shown, "abcd…");
        assert_eq!(UnicodeWidthStr::width(shown.as_str()), 5);
    }

    #[test]
    fn display_fit_keeps_wide_characters_whole() {
        let shown = display_fit("日本語", 4);
        assert_eq!(UnicodeWidthStr::width(shown.as_str()), 4);
        assert_eq!(shown, "日… ");
    }

    #[test]
    fn display_fit_drops_a_leading_zero_width_character() {
        assert_eq!(display_fit("\u{0301}x", 2), "x ");
    }

    #[test]
    fn display_fit_replaces_terminal_controls_and_format_state() {
        let shown = display_fit("a\x1b]0;t\x07\u{202e}", 20);
        assert!(!shown.contains('\x1b'));
        assert!(!shown.contains('\x07'));
        assert!(!shown.contains('\u{202e}'));
    }

    #[test]
    fn display_fit_measures_a_zwj_sequence_as_the_terminal_draws_it() {
        // Regression: a char-by-char sum counted the family emoji as 8 cells
        // while it renders as 2, so the cell came out 6 columns short.
        let family = "👩‍👩‍👧‍👦";
        let shown = display_fit(family, 6);
        assert_eq!(
            UnicodeWidthStr::width(shown.as_str()),
            6,
            "{shown:?} must fill exactly 6 cells"
        );
        assert!(shown.starts_with(family), "{shown:?}");
        assert!(
            !shown.contains('…'),
            "a 2-cell cluster fits in 6: {shown:?}"
        );
    }

    #[test]
    fn display_fit_is_byte_bounded_on_an_unbounded_zero_width_run() {
        // Regression: zero-width combining marks were copied without limit,
        // so a 16-cell column could carry megabytes.
        let hostile = format!("a{}", "\u{301}".repeat(1_048_576));
        let shown = display_fit(&hostile, 16);
        assert!(shown.len() <= 16 * 16 + 16, "len {}", shown.len());
        assert_eq!(UnicodeWidthStr::width(shown.as_str()), 16);
    }

    #[test]
    fn display_fit_with_zero_cells_is_empty() {
        assert_eq!(display_fit("hostile\x1b", 0), "");
    }

    #[test]
    fn format_control_policy_covers_both_branches() {
        assert!(is_format_control('\u{202e}'));
        assert!(!is_format_control('x'));
    }

    #[test]
    fn dispatch_text_field_rejects_controls_and_format_characters() {
        for (value, class, at) in [
            ("a\x1b[2J", DispatchTextClass::Control, 1),
            ("a\u{0085}", DispatchTextClass::Control, 1),
            ("a\u{009b}", DispatchTextClass::Control, 1),
            ("a\t", DispatchTextClass::Control, 1),
            ("a\n", DispatchTextClass::Control, 1),
            ("a\u{202e}", DispatchTextClass::Format, 1),
            ("a\u{2066}", DispatchTextClass::Format, 1),
            ("a\u{2028}", DispatchTextClass::Format, 1),
            ("a\u{feff}", DispatchTextClass::Format, 1),
        ] {
            assert_eq!(
                dispatch_text_field("identity", value),
                Err(DispatchTextRejected {
                    field: "identity",
                    class,
                    at
                })
            );
        }
    }

    #[test]
    fn dispatch_text_field_accepts_ordinary_identities() {
        for value in [
            "linear:THE-74",
            "/home/u/wt/my repo",
            "joiner\u{200d}kept",
            "claude",
            ".thegn/pipeline/THE-74/code/3.md",
            "\u{05d0}\u{4e2d}\u{1f600}",
            "",
        ] {
            assert_eq!(dispatch_text_field("identity", value), Ok(()));
        }
    }

    #[test]
    fn dispatch_text_rejected_message_never_echoes_the_value() {
        let value = "secret\x1b[2J";
        let error = dispatch_text_field("issue_id", value).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("issue_id"));
        assert!(!message.contains(value));
        assert!(!message.contains('\x1b'));
    }

    #[test]
    fn note_text_rejects_over_cap() {
        let big = "x".repeat(4_097);
        assert_eq!(note_text(&big), Err(NoteError::TooLong { len: 4_097 }));
        // Exact cap is OK
        let exact = "x".repeat(4_096);
        assert_eq!(note_text(&exact).unwrap(), exact);
    }

    // --- digest -------------------------------------------------------------

    #[test]
    fn digest_empty_inputs() {
        let got = digest(&[], &HashMap::new(), None);
        assert!(got.is_empty());
    }

    #[test]
    fn digest_roster_order_with_no_notes() {
        let rows = vec![
            row(1, "linear:A", Some("code"), "running", None),
            row(2, "linear:B", Some("review"), "queued", None),
        ];
        let notes: HashMap<i64, Vec<DispatchNote>> = HashMap::new();
        let got = digest(&rows, &notes, None);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].id, 1);
        assert_eq!(got[0].note_count, 0);
        assert!(got[0].latest_note.is_none());
        assert_eq!(got[1].id, 2);
        assert_eq!(got[1].report, None);
    }

    #[test]
    fn digest_counts_and_picks_latest_note() {
        let rows = vec![row(1, "linear:A", None, "done", Some("all good"))];
        let mut notes: HashMap<i64, Vec<DispatchNote>> = HashMap::new();
        notes.insert(
            1,
            vec![
                note(10, 1, 100, "started"),
                note(11, 1, 200, "linting"),
                note(12, 1, 300, "done"),
            ],
        );
        let got = digest(&rows, &notes, None);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].note_count, 3);
        assert_eq!(got[0].latest_note, Some((12, "done".to_string())));
        assert_eq!(got[0].report.as_deref(), Some("all good"));
    }

    #[test]
    fn digest_filters_by_since() {
        let rows = vec![row(1, "linear:A", None, "running", None)];
        let mut notes: HashMap<i64, Vec<DispatchNote>> = HashMap::new();
        notes.insert(1, vec![note(10, 1, 100, "old"), note(11, 1, 200, "new")]);
        let got = digest(&rows, &notes, Some(150));
        assert_eq!(got[0].note_count, 1);
        assert_eq!(got[0].latest_note, Some((11, "new".to_string())));
    }

    #[test]
    fn digest_ignores_unknown_row_ids_in_notes_map() {
        let rows = vec![row(1, "linear:A", None, "done", None)];
        let mut notes: HashMap<i64, Vec<DispatchNote>> = HashMap::new();
        notes.insert(2, vec![note(20, 2, 100, "orphan")]);
        notes.insert(3, vec![note(30, 3, 200, "another")]);
        // These must not panic — a note for a pruned row is silently ignored.
        let got = digest(&rows, &notes, None);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].note_count, 0);
    }

    #[test]
    fn digest_passes_report_through() {
        let rows = vec![
            row(
                1,
                "linear:A",
                Some("code"),
                "done",
                Some("verdict: done\nnext: review"),
            ),
            row(2, "linear:B", Some("review"), "queued", None),
        ];
        let got = digest(&rows, &HashMap::new(), None);
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0].report.as_deref(),
            Some("verdict: done\nnext: review")
        );
        assert_eq!(got[1].report, None);
    }

    // --- verdict ------------------------------------------------------------

    #[test]
    fn verdict_reads_the_shapes_workers_actually_wrote() {
        // Every string here is a real report opening from the 469-row roster.
        for (report, want) in [
            ("PASS", Verdict::Pass),
            ("PASS (ready for the merge queue)", Verdict::Pass),
            (
                "PASS; ready for the merge queue. Corrected observer authority",
                Verdict::Pass,
            ),
            (
                "verdict: done; commits: 57bd6e34 feat(the-32)",
                Verdict::Pass,
            ),
            (
                "done; commits: b8f133b0 (merge main into THE-59 lane)",
                Verdict::Pass,
            ),
            (
                "REVISE; reviewed THE-48 from base caef2f0e",
                Verdict::Revise,
            ),
            ("APPROVED with notes", Verdict::Pass),
            ("BLOCKED — the gate could not run", Verdict::Blocked),
            ("FAIL: two ratchet violations", Verdict::Fail),
        ] {
            assert_eq!(verdict_of(Some(report)), want, "report: {report:?}");
        }
    }

    #[test]
    fn verdict_accepts_passed_emphasis_and_dashed_lead_ins() {
        for (report, want) in [
            ("PASSED", Verdict::Pass),
            ("**PASS**", Verdict::Pass),
            ("**PASS** — gate green", Verdict::Pass),
            ("Verdict - PASS", Verdict::Pass),
            ("**Verdict:** PASS", Verdict::Pass),
            ("**Verdict**: PASS", Verdict::Pass),
            ("Verdict : PASS", Verdict::Pass),
            ("Verdict passed to the Lead for review", Verdict::None),
            ("verdict: **FAIL**", Verdict::Fail),
            ("_BLOCKED_ on credentials", Verdict::Blocked),
            // A word that merely starts with `verdict` is not a lead-in.
            ("verdicts pending", Verdict::None),
        ] {
            assert_eq!(verdict_of(Some(report)), want, "report: {report:?}");
        }
        // The point of reading these: an emphasised PASS without a gate line
        // is flagged instead of silently skipped.
        assert!(pass_without_gate_evidence("**PASS**\nlooks good"));
        assert!(pass_without_gate_evidence("PASSED"));
    }

    #[test]
    fn verdict_only_reads_the_opening_token() {
        // The dangerous direction: prose that MENTIONS a failure must not be
        // read as one. This body is from a real PASS verdict.
        assert_eq!(
            verdict_of(Some(
                "PASS\n\nNo remaining blocking injection, path, permission, swallowed-error \
                 or concurrency defect was found. Earlier rounds did FAIL."
            )),
            Verdict::Pass
        );
        // ... and a verdict is never inferred from a later line.
        assert_eq!(
            verdict_of(Some("Reviewed the diff.\nPASS")),
            Verdict::None,
            "only the first non-empty line carries the verdict"
        );
    }

    #[test]
    fn verdict_is_none_without_a_report() {
        assert_eq!(verdict_of(None), Verdict::None);
        assert_eq!(verdict_of(Some("")), Verdict::None);
        assert_eq!(verdict_of(Some("   \n  ")), Verdict::None);
        assert_eq!(verdict_of(Some("looked at it, seems fine")), Verdict::None);
    }

    #[test]
    fn disagreement_flags_the_pairs_that_actually_occurred() {
        use crate::issue::AgentDispatchStatus as S;
        // Roster rows 324/443/298: `failed` carrying a PASS/done report.
        assert!(verdict_disagrees_with_status(S::Failed, Verdict::Pass));
        assert!(verdict_disagrees_with_status(S::Abandoned, Verdict::Pass));
        // A `done` row carrying FAIL/BLOCKED is the inverse overclaim.
        assert!(verdict_disagrees_with_status(S::Done, Verdict::Fail));
        assert!(verdict_disagrees_with_status(S::Done, Verdict::Blocked));
        // A REVISE on a done row is NOT a disagreement: the stage worked and
        // asked for changes, which is a review doing its job. Sixteen rows in
        // the corpus are exactly this and none of them are defects.
        assert!(!verdict_disagrees_with_status(S::Done, Verdict::Revise));
        assert!(!verdict_disagrees_with_status(S::Done, Verdict::Pass));
        assert!(!verdict_disagrees_with_status(S::Running, Verdict::None));
    }

    #[test]
    fn gate_evidence_needs_a_structured_line_not_prose() {
        let good = "PASS\n\ngate: cargo nextest run --workspace -- 7676 passed, 24 skipped\n";
        assert_eq!(
            gate_evidence(good).map(|g| g.cited),
            Some("cargo nextest run --workspace -- 7676 passed, 24 skipped".to_string())
        );
        assert!(!pass_without_gate_evidence(good));

        // The report that motivated this, near-verbatim: it ADMITS the full
        // suite was not run, while listing scoped runs whose "(N passed)" a
        // prose heuristic would have accepted as proof.
        let row_468 = "Verdict: complete.\n\nVerification completed:\n                       - `just quick thegn-core`\n                       - `cargo nextest run -p thegn-host submodule_file` (2 passed)\n                       - `cargo nextest run -p thegn-host integrate` (22 passed)\n\n                       Not verified: the full workspace test suite.";
        assert_eq!(gate_evidence(row_468), None, "scoped runs are not the gate");
        assert!(
            pass_without_gate_evidence(row_468),
            "a completion claim with no cited gate must be flagged"
        );
    }

    #[test]
    fn only_a_pass_is_asked_for_gate_evidence() {
        // A REVISE or FAIL is a verdict about the code, not a claim that the
        // suite is green — demanding a gate there would be noise.
        assert!(!pass_without_gate_evidence(
            "REVISE; two ratchet violations"
        ));
        assert!(!pass_without_gate_evidence("FAIL: the queue gate is red"));
        assert!(!pass_without_gate_evidence(
            "BLOCKED — sandbox denied the socket"
        ));
        // An empty `gate:` is not evidence.
        assert!(pass_without_gate_evidence("PASS\ngate:   \n"));
        assert!(pass_without_gate_evidence("PASS\ngate: not run\n"));
        assert!(pass_without_gate_evidence("PASS\ngate: not ok\n"));
        assert!(pass_without_gate_evidence("PASS\ngate: pass\n"));
        assert!(pass_without_gate_evidence("PASS\ngate: trust me, passed\n"));
        assert!(pass_without_gate_evidence(
            "PASS\ngate: trust me -- passed\n"
        ));
        assert!(pass_without_gate_evidence(
            "PASS\ngate: trust me — exit 0\n"
        ));
        assert!(!pass_without_gate_evidence(
            "PASS\ngate: cargo test failure_modes — 12 passed, 0 skipped\n"
        ));
        assert!(pass_without_gate_evidence(
            "PASS\ngate: cargo test — 0 passed\n"
        ));
        assert!(pass_without_gate_evidence(
            "PASS\ngate: cargo nextest run --workspace\n"
        ));
        assert!(pass_without_gate_evidence(
            "PASS\ngate: cargo nextest run --workspace — failed\n"
        ));
        assert!(!pass_without_gate_evidence(
            "PASS\ngate: just ci — exit 0\n"
        ));
    }

    #[test]
    fn gate_result_follows_the_last_separator_of_either_spelling() {
        // Regression: ` -- ` was always preferred over ` — `, so a command
        // carrying runner args (`cargo test -- --nocapture`) split at the
        // args and a genuine em-dash result was rejected.
        let cited = "cargo test -- --nocapture — 12 passed, 1 skipped";
        assert_eq!(
            gate_evidence(&format!("PASS\ngate: {cited}\n")).map(|g| g.cited),
            Some(cited.to_string())
        );
        assert!(!pass_without_gate_evidence(
            "PASS\ngate: cargo nextest run — --no-fail-fast -- 5 passed\n"
        ));
        // A failure after the last separator is still a failure.
        assert!(pass_without_gate_evidence(
            "PASS\ngate: cargo test -- 5 passed — failed\n"
        ));
        // Regression: an explicit failure after a runner-argument separator
        // remains a failure even when a later separator introduces a success.
        assert!(pass_without_gate_evidence(
            "PASS\ngate: just ci -- exit 1 (gate failed) — 12 passed\n"
        ));
    }

    #[test]
    fn an_explicitly_failed_gate_line_is_not_erased_by_a_later_passing_one() {
        // Regression: `gate_evidence` returned the first meaningful line and
        // skipped the failed one, so a report admitting a red full gate was
        // blessed by a later scoped run.
        let report = "PASS\ngate: just ci -- failed\ngate: cargo test -p thegn-core -- 3 passed\n";
        assert_eq!(gate_evidence(report), None);
        assert!(pass_without_gate_evidence(report));
        let report = "PASS\ngate: cargo test -p thegn-core -- 3 passed\ngate: just ci — not run\n";
        assert_eq!(gate_evidence(report), None);
        // A failure-shaped word in the command alone is not a failure, and
        // a malformed extra line without a recorded failure does not veto.
        let report = "PASS\ngate: cargo test failure_modes — 12 passed\ngate: see artifact\n";
        assert_eq!(
            gate_evidence(report).map(|g| g.cited),
            Some("cargo test failure_modes — 12 passed".to_string())
        );
    }

    #[test]
    fn explicit_negative_gate_forms_veto_in_either_order() {
        // Regression: a nonzero exit code, a red result, and a separator-free
        // `not run` all escaped the failure veto, so a later passing scoped
        // citation blessed a report admitting the full gate did not pass.
        let passing = "gate: cargo test -p thegn-core -- 3 passed";
        for failed in [
            "gate: just ci -- exit 1",
            "gate: just ci — exit 2",
            "gate: just ci -- red",
            "gate: just ci — red",
            "gate: not run",
            "gate: did not run",
        ] {
            for report in [
                format!("PASS\n{failed}\n{passing}\n"),
                format!("PASS\n{passing}\n{failed}\n"),
            ] {
                assert_eq!(gate_evidence(&report), None, "report: {report:?}");
                assert!(pass_without_gate_evidence(&report), "report: {report:?}");
            }
        }
    }

    #[test]
    fn failure_words_in_runner_arguments_do_not_veto_gate_evidence() {
        // Regression: `failure_modes` after ` -- ` is a test-binary argument,
        // not a recorded failure, so a valid earlier gate citation survives.
        let report = "PASS\ngate: just ci -- exit 0\ngate: cargo test -- failure_modes\n";
        assert_eq!(
            gate_evidence(report).map(|g| g.cited),
            Some("just ci -- exit 0".to_string())
        );
        assert!(!pass_without_gate_evidence(report));
    }

    #[test]
    fn overlapping_gate_delimiters_are_rejected_without_panicking() {
        // Regression: ` -- — ` shared a space so slicing the segment between
        // the two separators panicked on a worker-authored report.
        let report = "PASS\ngate: cargo test -- — 12 passed\n";
        assert_eq!(gate_evidence(report), None);
        assert!(pass_without_gate_evidence(report));
        let report = "PASS\ngate: cargo test -- — 12 passed\ngate: just ci -- exit 0\n";
        assert_eq!(
            gate_evidence(report).map(|g| g.cited),
            Some("just ci -- exit 0".to_string())
        );
        assert!(!pass_without_gate_evidence(report));
    }

    #[test]
    fn display_clip_cuts_by_display_width() {
        let clipped = display_clip("日本語テキスト", 6);
        assert!(UnicodeWidthStr::width(clipped.as_str()) <= 6, "{clipped:?}");
        assert!(clipped.ends_with('…'), "{clipped:?}");
        assert_eq!(display_clip("ab日", 3), "ab…");
    }

    #[test]
    fn display_clip_keeps_wide_utf8_clusters_within_their_cell_budget() {
        let script = "स्ते";
        let clipped = display_clip_meta(script, 2);
        assert_eq!(clipped.text, script);
        assert_eq!(clipped.shown_cells, 2);
        assert!(!clipped.truncated);
    }

    #[test]
    fn display_clip_keeps_combining_marks_with_their_base() {
        let clipped = display_clip("e\u{301}e\u{301}e\u{301}x", 3);
        assert!(!clipped.ends_with('\u{301}'), "{clipped:?}");
        assert_eq!(clipped, "e\u{301}e\u{301}…");
        assert_eq!(display_clip("ae\u{301}\u{302}x", 2), "a…");
    }

    #[test]
    fn display_clip_does_not_pad_and_matches_ascii_truncate() {
        assert_eq!(display_clip("short", 10), "short");
        assert_eq!(display_clip("hello world", 8), "hello w…");
        assert_eq!(display_clip("hello world", 7), "hello…");
        assert_eq!(display_clip("ab", 1), "…");
        assert_eq!(display_clip("anything", 0), "");
    }

    #[test]
    fn display_clip_replaces_controls() {
        let clipped = display_clip("\x1b]52;c;AAAA\x07\u{202e}\u{200b}", 40);
        assert_eq!(clipped, "�]52;c;AAAA���");
        assert!(clipped.chars().all(|c| !c.is_control()));
    }

    #[test]
    fn hostile_display_matrix_is_safe_bounded_and_cluster_atomic() {
        use crate::msg::terminal_safe;

        let invalid_utf8 = String::from_utf8_lossy(&[0xf0, 0x28, 0x8c, 0x28]).into_owned();
        let long = "x".repeat(1_048_576);
        let cases = [
            (
                "pretty",
                "ESC \x1b[31m CSI \x1b[0m OSC \x1b]0;title\x07 OSC52 \x1b]52;c;AAAA\x07",
            ),
            (
                "minified",
                "\x1b[31m\x1b]52;c;AAAA\x07\u{9b}\u{9d}\u{7f}\u{202e}\u{2066}\u{200b}",
            ),
            ("c1", "\u{80}\u{85}\u{90}\u{9b}\u{9d}\u{9f}"),
            ("bidi", "left\u{202a}right\u{202e}end\u{2066}"),
            ("zero-width", "\u{200b}\u{200c}\u{200d}\u{2060}text"),
            ("zwj", "👩‍👩‍👧‍👦 family"),
            ("combining", "a\u{301}\u{302}\u{303}b\u{301}c"),
            ("wide", "日本語テキスト"),
            ("invalid utf8 loss", &invalid_utf8),
            ("one mib label", &long),
        ];

        for (name, input) in cases {
            let cell = display_cell(input);
            let clipped = display_clip(input, 64);
            let metadata = display_clip_meta(input, 64);
            let diagnostic = terminal_safe(input);
            assert!(
                cell.chars()
                    .all(|c| !c.is_control() && !is_format_control(c)),
                "display_cell leaked {name}: {cell:?}"
            );
            assert!(
                clipped
                    .chars()
                    .all(|c| !c.is_control() && !is_format_control(c)),
                "display_clip leaked {name}: {clipped:?}"
            );
            assert!(
                diagnostic.chars().all(|c| {
                    (!c.is_control() || c == '\n' || c == '\t') && !is_format_control(c)
                }),
                "terminal_safe leaked {name}: {diagnostic:?}"
            );
            assert!(cell.chars().count() <= input.chars().count());
            assert!(diagnostic.chars().count() <= input.chars().count());
            assert!(metadata.shown_cells <= 64);
            assert_eq!(metadata.text, clipped);
            assert_eq!(
                metadata.shown_cells,
                UnicodeWidthStr::width(clipped.as_str())
            );
            assert_eq!(metadata.truncated, clipped.ends_with('…'));
            assert!(clipped.is_empty() || !clipped.ends_with('\u{301}'));
        }

        let combining = display_clip_meta("a\u{301}\u{302}bc", 2);
        assert_eq!(combining.text, "a\u{301}\u{302}…");
        assert_eq!(combining.shown_cells, 2);
        assert!(combining.truncated);

        let zwj = display_clip_meta("👩‍👩‍👧‍👦x", 2);
        assert_eq!(zwj.shown_cells, 1);
        assert_eq!(zwj.text, "…");
        assert!(zwj.truncated);

        let long_combining = format!("a{}", "\u{301}".repeat(1_048_576));
        let long_combining = display_clip_meta(&long_combining, 4);
        assert_eq!(long_combining.text, "…");
        assert_eq!(long_combining.shown_cells, 1);
        assert!(long_combining.truncated);
    }
}
