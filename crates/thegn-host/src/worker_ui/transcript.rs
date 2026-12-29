//! The event-backed worker transcript: what the worker pane shows instead of
//! a terminal grid.
//!
//! History is bounded (oldest lines drop first and leave a marker), rendering
//! is virtualized (only the visible window is wrapped), every provider string
//! is secret-redacted before it is stored, and events are applied at most
//! once: by the durable log sequence first, then by provider event id, so a
//! reconnect that re-reads overlapping rows never duplicates a line.

use std::collections::{HashSet, VecDeque};

use thegn_core::db_workers::WorkerEventRow;

use super::text;

/// Transcript lines kept per worker.
pub(crate) const TRANSCRIPT_LINES: usize = 2000;
/// Output lines kept under a compact tool-call line.
pub(crate) const TOOL_TAIL_LINES: usize = 3;
/// Upper bound for provider text retained from one event.
pub(crate) const PROVIDER_EVENT_BYTES: usize = 64 * 1024;
/// Upper bound for a single retained transcript line.
pub(crate) const TRANSCRIPT_LINE_BYTES: usize = 4 * 1024;
/// Upper bound for rows expanded from one provider event.
const EVENT_LINE_LIMIT: usize = 256;
/// Provider event ids remembered for dedupe (the ledger retains fewer).
const SEEN_IDS: usize = 4 * thegn_core::db_workers::EVENT_RETENTION;

/// Provider output that starts with this prefix is a tool call: the rest of
/// the first line names the tool and its arguments, the following lines are
/// its output.
pub(crate) const TOOL_PREFIX: &str = "tool:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineKind {
    /// Worker prose.
    Text,
    /// A compact tool call.
    Tool,
    /// A line of a tool call's output tail.
    ToolOutput,
    /// A lifecycle change.
    State,
    /// An approval request or its resolution.
    Approval,
    /// A result artifact.
    Artifact,
    /// A message the operator sent.
    Sent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TranscriptLine {
    pub kind: LineKind,
    pub text: String,
}

/// One worker's transcript.
#[derive(Debug, Clone)]
pub(crate) struct WorkerTranscript {
    lines: VecDeque<TranscriptLine>,
    cap: usize,
    dropped: usize,
    last_seq: i64,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
}

impl Default for WorkerTranscript {
    fn default() -> Self {
        Self::with_capacity(TRANSCRIPT_LINES)
    }
}

impl WorkerTranscript {
    pub(crate) fn with_capacity(cap: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            cap: cap.max(1),
            dropped: 0,
            last_seq: 0,
            seen: HashSet::new(),
            seen_order: VecDeque::new(),
        }
    }

    /// The log sequence the next read resumes after.
    pub(crate) fn cursor(&self) -> i64 {
        self.last_seq
    }

    pub(crate) fn len(&self) -> usize {
        self.lines.len()
    }

    /// Lines dropped off the front by the history bound.
    pub(crate) fn dropped(&self) -> usize {
        self.dropped
    }

    pub(crate) fn lines(&self) -> impl Iterator<Item = &TranscriptLine> {
        self.lines.iter()
    }

    /// Apply one log row. Returns `false` and adds no lines for a duplicate.
    /// A duplicate provider id at a newer sequence still advances the durable
    /// cursor so reconnect reads do not repeat it.
    pub(crate) fn apply(&mut self, row: &WorkerEventRow) -> bool {
        if row.seq <= self.last_seq || self.seen.contains(&row.provider_event_id) {
            self.last_seq = self.last_seq.max(row.seq);
            return false;
        }
        self.last_seq = row.seq;
        self.remember(row.provider_event_id.clone());
        for line in lines_for(row) {
            self.push(line);
        }
        true
    }

    /// Apply a batch; returns how many rows were new.
    pub(crate) fn apply_all(&mut self, rows: &[WorkerEventRow]) -> usize {
        rows.iter().filter(|row| self.apply(row)).count()
    }

    /// Echo a message the operator sent (it is not a provider event).
    pub(crate) fn push_sent(&mut self, message: &str) {
        for line in bounded_redact(message).lines().take(EVENT_LINE_LIMIT) {
            self.push(TranscriptLine {
                kind: LineKind::Sent,
                text: bounded_line(format!("> {line}")),
            });
        }
    }

    fn remember(&mut self, id: String) {
        if self.seen.insert(id.clone()) {
            self.seen_order.push_back(id);
        }
        while self.seen_order.len() > SEEN_IDS {
            if let Some(old) = self.seen_order.pop_front() {
                self.seen.remove(&old);
            }
        }
    }

    fn push(&mut self, line: TranscriptLine) {
        self.lines.push_back(TranscriptLine {
            kind: line.kind,
            text: bounded_line(line.text),
        });
        while self.lines.len() > self.cap {
            self.lines.pop_front();
            self.dropped += 1;
        }
    }

    /// The visible window: `rows` rows of exactly `cols` cells, `scroll` rows
    /// up from the newest. Only the lines that reach the window are wrapped.
    pub(crate) fn render(&self, cols: usize, rows: usize, scroll: usize) -> Vec<String> {
        let want = rows.saturating_add(scroll.min(4096));
        let mut wrapped: Vec<String> = Vec::new();
        let mut reached_top = true;
        let vertical = crate::caps::active_glyphs().box_v;
        for line in self.lines.iter().rev() {
            if wrapped.len() >= want {
                reached_top = false;
                break;
            }
            let indent = match line.kind {
                LineKind::ToolOutput => format!("  {vertical} "),
                _ => String::new(),
            };
            let body_cols = cols.saturating_sub(text::width(&indent)).max(1);
            let remaining = want.saturating_sub(wrapped.len()).max(1);
            let mut parts = text::wrap_tail(&line.text, body_cols, remaining);
            for (i, part) in parts.iter_mut().enumerate() {
                let lead = if i == 0 || indent.is_empty() {
                    indent.clone()
                } else {
                    format!("  {vertical} ")
                };
                *part = format!("{lead}{part}");
            }
            wrapped.extend(parts.into_iter().rev());
        }
        if reached_top && self.dropped > 0 && wrapped.len() < want {
            wrapped.push(format!(
                "{} {} earlier lines dropped",
                crate::caps::active_glyphs().ellipsis,
                self.dropped
            ));
        }
        wrapped.reverse();
        // `wrapped` now ends at the newest row; cut the window `scroll` up.
        // Scrolling stops once the oldest row reaches the top of the window.
        let end = wrapped
            .len()
            .saturating_sub(scroll)
            .max(rows.min(wrapped.len()));
        let start = end.saturating_sub(rows);
        // Bottom-anchored, like a chat: a short history sits above the input.
        let mut out = vec![" ".repeat(cols); rows - (end - start)];
        out.extend(wrapped[start..end].iter().map(|row| text::fit(row, cols)));
        out
    }
}

/// The transcript lines one event produces. Provider text is redacted here,
/// before it is stored anywhere in the UI.
pub(crate) fn lines_for(row: &WorkerEventRow) -> Vec<TranscriptLine> {
    let line = |kind, text: String| TranscriptLine { kind, text };
    let glyphs = crate::caps::active_glyphs();
    match row.kind.as_str() {
        "state" => vec![line(
            LineKind::State,
            format!("{} {}", glyphs.middot, bounded_redact(&row.detail)),
        )],
        "output" => output_lines(&bounded_redact(&row.detail)),
        "approval_requested" => {
            let summary = bounded_redact(row.approval_summary.as_deref().unwrap_or(""));
            vec![line(
                LineKind::Approval,
                format!("? approval needed: {}", summary),
            )]
        }
        "approval_resolved" => vec![line(
            LineKind::Approval,
            format!("{} approval resolved", glyphs.check),
        )],
        "artifact" => {
            let mut parts = row.detail.split('\n');
            let name = bounded_redact(parts.next().unwrap_or(""));
            let media = bounded_redact(parts.next().unwrap_or(""));
            let _uri = bounded_redact(parts.next().unwrap_or(""));
            vec![line(
                LineKind::Artifact,
                format!(
                    "{} result: {} ({media})",
                    glyphs.diamond_filled,
                    name.trim()
                ),
            )]
        }
        // Cost moves the row's spend; it is not transcript text.
        "cost" => Vec::new(),
        other => vec![line(
            LineKind::State,
            format!("{} {}", glyphs.middot, bounded_redact(other)),
        )],
    }
}

fn output_lines(text: &str) -> Vec<TranscriptLine> {
    let glyph = crate::caps::active_glyphs().arrow_right;
    let Some(rest) = text.strip_prefix(TOOL_PREFIX) else {
        return text
            .lines()
            .take(EVENT_LINE_LIMIT)
            .map(|l| TranscriptLine {
                kind: LineKind::Text,
                text: bounded_line(l.to_string()),
            })
            .collect();
    };
    let mut lines = rest.lines();
    let call = bounded_line(lines.next().unwrap_or("").trim().to_string());
    let output_count = lines.clone().filter(|l| !l.trim().is_empty()).count();
    let header = if output_count == 0 {
        format!("{glyph} {call}")
    } else {
        format!("{glyph} {call} ({output_count} lines)")
    };
    let mut out = vec![TranscriptLine {
        kind: LineKind::Tool,
        text: header,
    }];
    let mut tail = VecDeque::with_capacity(TOOL_TAIL_LINES);
    for output in rest.lines().skip(1).filter(|l| !l.trim().is_empty()) {
        if tail.len() == TOOL_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(output);
    }
    out.extend(tail.into_iter().map(|l| TranscriptLine {
        kind: LineKind::ToolOutput,
        text: bounded_line(l.to_string()),
    }));
    out
}

fn bounded_redact(value: &str) -> String {
    let mut end = value.len().min(PROVIDER_EVENT_BYTES);
    while !value.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    if end < value.len() {
        // Avoid retaining the tail of a credential cut at the byte limit.
        end = value[..end].rfind(char::is_whitespace).unwrap_or(0);
    }
    let mut safe = text::redact(&value[..end]);
    if end < value.len() {
        safe.push_str(" [event truncated]");
    }
    bounded_line(safe)
}

fn bounded_line(value: String) -> String {
    if value.len() <= TRANSCRIPT_LINE_BYTES {
        return value;
    }
    let ellipsis = crate::caps::active_glyphs().ellipsis;
    let mut end = TRANSCRIPT_LINE_BYTES.saturating_sub(ellipsis.len());
    while !value.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    format!("{}{ellipsis}", &value[..end])
}
