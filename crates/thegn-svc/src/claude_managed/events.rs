//! Session events: the SSE framing parser, typed events, and the dedupe that
//! makes a reconnect lossless.
//!
//! SSE has no replay: a dropped stream silently loses everything emitted
//! until the next connection. The consolidating reconnect (see
//! [`super::client::EventFollower`]) opens the new stream first, lists the
//! session's event history, admits only the events this follower has not seen
//! ([`EventDeduper`]), then tails the stream through the same dedupe.

use std::collections::{HashSet, VecDeque};

use serde_json::Value;

use super::{Field, ManagedError, require};

/// Largest SSE line or event payload accepted before the stream is treated as
/// broken (a session event is at most a few hundred KiB of JSON).
pub const SSE_FRAME_LIMIT: usize = 4 * 1024 * 1024;

/// One dispatched SSE event (`event:` name and joined `data:` lines).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub id: Option<String>,
    pub data: String,
}

/// Incremental SSE parser (WHATWG event-stream framing). Feed it chunks as
/// they arrive, in any split; it returns the frames completed by each chunk.
/// Comment lines (`:` heartbeats) and unknown fields are ignored.
#[derive(Debug, Default)]
pub struct SseParser {
    line: Vec<u8>,
    /// The previous chunk ended in `\r`; a leading `\n` in the next chunk
    /// belongs to the same line terminator.
    pending_cr: bool,
    event: Option<String>,
    id: Option<String>,
    data: String,
    has_data: bool,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseFrame>, SseError> {
        let mut frames = Vec::new();
        for &b in chunk {
            if self.pending_cr {
                self.pending_cr = false;
                if b == b'\n' {
                    continue;
                }
            }
            match b {
                b'\r' => {
                    self.pending_cr = true;
                    self.end_line(&mut frames)?;
                }
                b'\n' => self.end_line(&mut frames)?,
                _ => {
                    if self.line.len() >= SSE_FRAME_LIMIT {
                        return Err(SseError::TooLarge);
                    }
                    self.line.push(b);
                }
            }
        }
        Ok(frames)
    }

    fn end_line(&mut self, frames: &mut Vec<SseFrame>) -> Result<(), SseError> {
        let line = std::mem::take(&mut self.line);
        if line.is_empty() {
            if self.has_data {
                frames.push(SseFrame {
                    event: self.event.take(),
                    id: self.id.clone(),
                    data: std::mem::take(&mut self.data),
                });
            } else {
                self.event = None;
            }
            self.has_data = false;
            return Ok(());
        }
        let line = String::from_utf8(line).map_err(|_| SseError::NotUtf8)?;
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line.as_str(), ""),
        };
        match field {
            "data" => {
                if self.has_data {
                    self.data.push('\n');
                }
                if self.data.len() + value.len() > SSE_FRAME_LIMIT {
                    return Err(SseError::TooLarge);
                }
                self.data.push_str(value);
                self.has_data = true;
            }
            "event" => self.event = Some(value.to_string()),
            "id" if !value.contains('\0') => self.id = Some(value.to_string()),
            _ => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseError {
    TooLarge,
    NotUtf8,
}

impl std::fmt::Display for SseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => write!(f, "event stream frame exceeded {SSE_FRAME_LIMIT} bytes"),
            Self::NotUtf8 => f.write_str("event stream line is not UTF-8"),
        }
    }
}

impl std::error::Error for SseError {}

/// Why a session went idle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    /// Waiting on the client: a tool confirmation or custom tool result for
    /// each id in `event_ids`.
    RequiresAction {
        event_ids: Vec<String>,
    },
    BudgetReached,
    RetriesExhausted,
    Other(String),
}

/// The typed part of a session event. Unknown types are tolerated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    /// `agent.message`; `text` joins the text blocks.
    AgentMessage {
        text: String,
    },
    AgentToolUse {
        name: Option<String>,
    },
    AgentToolResult {
        tool_use_id: Option<String>,
    },
    AgentCustomToolUse {
        name: Option<String>,
    },
    StatusRunning,
    StatusIdle {
        stop_reason: StopReason,
    },
    StatusRescheduled,
    StatusTerminated,
    /// `session.usage`; `list_cost_cents` from `list_cost.amount` when it is
    /// an integer minor-unit string or number.
    Usage {
        list_cost_cents: Option<u64>,
    },
    SessionError {
        message: Option<String>,
    },
    Unknown,
}

/// A parsed session event. `raw` keeps the full payload for later children.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionEvent {
    /// Persisted events carry an id; stream-only previews do not.
    pub id: Option<String>,
    /// The wire `type`, e.g. `agent.message`.
    pub event_type: String,
    pub kind: EventKind,
    pub raw: Value,
}

impl SessionEvent {
    /// Whether this event is a session status transition.
    pub fn is_status(&self) -> bool {
        matches!(
            self.kind,
            EventKind::StatusRunning
                | EventKind::StatusIdle { .. }
                | EventKind::StatusRescheduled
                | EventKind::StatusTerminated
        )
    }

    /// The session's turn is over: terminated, or idle for any reason other
    /// than waiting on the client.
    pub fn is_terminal(&self) -> bool {
        match &self.kind {
            EventKind::StatusTerminated => true,
            EventKind::StatusIdle { stop_reason } => {
                !matches!(stop_reason, StopReason::RequiresAction { .. })
            }
            _ => false,
        }
    }
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

fn stop_reason(operation: &str, v: &Value) -> Result<StopReason, ManagedError> {
    let reason = v.get("stop_reason").unwrap_or(&Value::Null);
    match reason.get("type").and_then(Value::as_str).unwrap_or("") {
        "end_turn" => Ok(StopReason::EndTurn),
        "requires_action" => {
            let Some(Value::Array(ids)) = reason.get("event_ids") else {
                return Err(ManagedError::BetaShape {
                    operation: operation.to_string(),
                    field: "stop_reason.event_ids".to_string(),
                });
            };
            let mut event_ids = Vec::with_capacity(ids.len());
            for id in ids {
                let Some(id) = id.as_str() else {
                    return Err(ManagedError::BetaShape {
                        operation: operation.to_string(),
                        field: "stop_reason.event_ids".to_string(),
                    });
                };
                event_ids.push(id.to_string());
            }
            Ok(StopReason::RequiresAction { event_ids })
        }
        "budget_reached" => Ok(StopReason::BudgetReached),
        "retries_exhausted" => Ok(StopReason::RetriesExhausted),
        other => Ok(StopReason::Other(other.to_string())),
    }
}

fn cents(v: &Value) -> Option<u64> {
    let amount = v.get("usage")?.get("list_cost")?.get("amount")?;
    amount
        .as_u64()
        .or_else(|| amount.as_str().and_then(|s| s.parse().ok()))
}

/// Parse one event object (from an SSE `data:` payload or a list page).
pub fn parse_event_value(operation: &str, raw: Value) -> Result<SessionEvent, ManagedError> {
    require(operation, &raw, &[("type", Field::Str)])?;
    let event_type = str_field(&raw, "type").unwrap_or_default();
    let preview = event_type == "event_start" || event_type == "event_delta";
    if !preview {
        require(operation, &raw, &[("id", Field::Str)])?;
    }
    let kind = match event_type.as_str() {
        "agent.message" => {
            require(operation, &raw, &[("content", Field::Array)])?;
            let text = raw["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("");
            EventKind::AgentMessage { text }
        }
        "agent.tool_use" | "agent.mcp_tool_use" => EventKind::AgentToolUse {
            name: str_field(&raw, "name"),
        },
        "agent.tool_result" | "agent.mcp_tool_result" => EventKind::AgentToolResult {
            tool_use_id: str_field(&raw, "tool_use_id"),
        },
        "agent.custom_tool_use" => EventKind::AgentCustomToolUse {
            name: str_field(&raw, "name"),
        },
        "session.status_running" => EventKind::StatusRunning,
        "session.status_idle" => EventKind::StatusIdle {
            stop_reason: stop_reason(operation, &raw)?,
        },
        "session.status_rescheduled" => EventKind::StatusRescheduled,
        "session.status_terminated" => EventKind::StatusTerminated,
        "session.usage" => EventKind::Usage {
            list_cost_cents: cents(&raw),
        },
        "session.error" => EventKind::SessionError {
            message: raw
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string),
        },
        _ => EventKind::Unknown,
    };
    Ok(SessionEvent {
        id: str_field(&raw, "id"),
        event_type,
        kind,
        raw,
    })
}

/// Parse an SSE `data:` payload.
pub fn parse_event(operation: &str, data: &str) -> Result<SessionEvent, ManagedError> {
    let raw: Value = serde_json::from_str(data).map_err(|_| ManagedError::BetaShape {
        operation: operation.to_string(),
        field: "<json>".to_string(),
    })?;
    parse_event_value(operation, raw)
}

/// Remembers event ids already handed to the consumer.
#[derive(Debug, Default)]
pub struct EventDeduper {
    seen: HashSet<String>,
}

impl EventDeduper {
    /// True the first time an id is offered; events without an id (stream
    /// previews) are always admitted.
    pub fn admit(&mut self, event: &SessionEvent) -> bool {
        match &event.id {
            Some(id) => self.seen.insert(id.clone()),
            None => true,
        }
    }

    pub fn has_seen(&self, event: &SessionEvent) -> bool {
        event.id.as_ref().is_some_and(|id| self.seen.contains(id))
    }
}

/// An event queued for the consumer, with whether delivering it ends the
/// follow.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Queued {
    pub event: SessionEvent,
    pub ends: bool,
}

/// Admit the unseen events of a history listing, in order. Only the newest
/// status event of the listing can end the follow: an older idle in history
/// belongs to an earlier turn, not to the session's current state.
pub(crate) fn consolidate_history(
    dedupe: &mut EventDeduper,
    history: Vec<SessionEvent>,
) -> VecDeque<Queued> {
    let last_status = history.iter().rposition(SessionEvent::is_status);
    history
        .into_iter()
        .enumerate()
        .filter_map(|(i, event)| {
            let ends = Some(i) == last_status && event.is_terminal();
            dedupe.admit(&event).then_some(Queued { event, ends })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frames(chunks: &[&[u8]]) -> Vec<SseFrame> {
        let mut p = SseParser::new();
        chunks.iter().flat_map(|c| p.push(c).unwrap()).collect()
    }

    #[test]
    fn sse_frames_survive_any_chunk_split() {
        let wire = b": heartbeat\n\nevent: agent.message\ndata: {\"a\":\r\ndata: 1}\r\n\r\nid: 7\ndata: x\n\n";
        let whole = frames(&[wire]);
        assert_eq!(
            whole,
            vec![
                SseFrame {
                    event: Some("agent.message".into()),
                    id: None,
                    data: "{\"a\":\n1}".into()
                },
                SseFrame {
                    event: None,
                    id: Some("7".into()),
                    data: "x".into()
                },
            ]
        );
        // Every split point, including inside `\r\n`, yields the same frames.
        for cut in 0..wire.len() {
            assert_eq!(frames(&[&wire[..cut], &wire[cut..]]), whole, "cut at {cut}");
        }
        // Byte-at-a-time.
        let bytes: Vec<&[u8]> = wire.chunks(1).collect();
        assert_eq!(frames(&bytes), whole);
    }

    #[test]
    fn sse_comments_and_unknown_fields_are_ignored() {
        let got = frames(&[b":ping\nretry: 10\nfoo: bar\n\n:ping\n\ndata\n\n"]);
        assert_eq!(
            got,
            vec![SseFrame {
                event: None,
                id: None,
                data: String::new()
            }]
        );
    }

    #[test]
    fn sse_oversized_line_is_an_error() {
        let mut p = SseParser::new();
        let big = vec![b'a'; SSE_FRAME_LIMIT + 1];
        assert_eq!(p.push(&big), Err(SseError::TooLarge));
    }

    #[test]
    fn typed_events_parse_and_unknown_types_are_tolerated() {
        let cases = [
            (
                json!({"type":"agent.message","id":"e1","content":[{"type":"text","text":"Hi "},{"type":"text","text":"there"}]}),
                EventKind::AgentMessage {
                    text: "Hi there".into(),
                },
            ),
            (
                json!({"type":"agent.tool_use","id":"e2","name":"bash","input":{}}),
                EventKind::AgentToolUse {
                    name: Some("bash".into()),
                },
            ),
            (
                json!({"type":"agent.tool_result","id":"e3","tool_use_id":"e2"}),
                EventKind::AgentToolResult {
                    tool_use_id: Some("e2".into()),
                },
            ),
            (
                json!({"type":"session.status_running","id":"e4"}),
                EventKind::StatusRunning,
            ),
            (
                json!({"type":"session.status_idle","id":"e5","stop_reason":{"type":"requires_action","event_ids":["e9"]}}),
                EventKind::StatusIdle {
                    stop_reason: StopReason::RequiresAction {
                        event_ids: vec!["e9".into()],
                    },
                },
            ),
            (
                json!({"type":"session.status_terminated","id":"e6"}),
                EventKind::StatusTerminated,
            ),
            (
                json!({"type":"session.usage","id":"e7","usage":{"list_cost":{"amount":"250","currency":"USD"}}}),
                EventKind::Usage {
                    list_cost_cents: Some(250),
                },
            ),
            (
                json!({"type":"session.error","id":"e8","error":{"type":"mcp_error","message":"boom"}}),
                EventKind::SessionError {
                    message: Some("boom".into()),
                },
            ),
            (
                json!({"type":"span.model_request_start","id":"e9","new_field":1}),
                EventKind::Unknown,
            ),
        ];
        for (raw, want) in cases {
            let ev = parse_event("stream", &raw.to_string()).unwrap();
            assert_eq!(ev.kind, want, "{raw}");
        }
    }

    #[test]
    fn events_missing_relied_on_fields_name_them() {
        let err = parse_event("stream", r#"{"id":"e1"}"#).unwrap_err();
        assert!(matches!(err, ManagedError::BetaShape { ref field, .. } if field == "type"));
        let err = parse_event("stream", r#"{"type":"agent.message"}"#).unwrap_err();
        assert!(matches!(err, ManagedError::BetaShape { ref field, .. } if field == "id"));
        let err = parse_event(
            "stream",
            r#"{"type":"agent.message","id":"e","content":"x"}"#,
        )
        .unwrap_err();
        assert!(matches!(err, ManagedError::BetaShape { ref field, .. } if field == "content"));
        // Previews carry no id of their own.
        let ev = parse_event("stream", r#"{"type":"event_delta","event_id":"e"}"#).unwrap();
        assert_eq!(ev.id, None);
    }

    #[test]
    fn requires_action_event_ids_must_be_an_array_of_strings() {
        for payload in [
            json!({"type":"session.status_idle","id":"e1","stop_reason":{"type":"requires_action"}}),
            json!({"type":"session.status_idle","id":"e1","stop_reason":{"type":"requires_action","event_ids":"e2"}}),
            json!({"type":"session.status_idle","id":"e1","stop_reason":{"type":"requires_action","event_ids":["e2",3]}}),
        ] {
            let error = parse_event_value("stream", payload).unwrap_err();
            assert!(
                matches!(error, ManagedError::BetaShape { ref field, .. } if field == "stop_reason.event_ids")
            );
        }
    }

    fn ev(id: &str, raw: Value) -> SessionEvent {
        let mut raw = raw;
        raw["id"] = json!(id);
        parse_event_value("t", raw).unwrap()
    }

    #[test]
    fn dedupe_admits_each_id_once_and_previews_always() {
        let mut d = EventDeduper::default();
        let a = ev("a", json!({"type":"session.status_running"}));
        assert!(d.admit(&a));
        assert!(!d.admit(&a));
        assert!(d.has_seen(&a));
        let p = parse_event("t", r#"{"type":"event_start","event":{}}"#).unwrap();
        assert!(d.admit(&p) && d.admit(&p));
    }

    #[test]
    fn history_consolidation_skips_seen_and_ends_only_on_newest_status() {
        let mut d = EventDeduper::default();
        let old_idle = ev(
            "1",
            json!({"type":"session.status_idle","stop_reason":{"type":"end_turn"}}),
        );
        let msg = ev("2", json!({"type":"user.message","content":[]}));
        let running = ev("3", json!({"type":"session.status_running"}));
        d.admit(&old_idle);
        let q = consolidate_history(&mut d, vec![old_idle.clone(), msg.clone(), running.clone()]);
        assert_eq!(
            q.iter()
                .map(|q| (q.event.id.clone(), q.ends))
                .collect::<Vec<_>>(),
            vec![(Some("2".into()), false), (Some("3".into()), false)]
        );
        // A gap that ends in an end_turn idle ends the follow.
        let done = ev(
            "4",
            json!({"type":"session.status_idle","stop_reason":{"type":"end_turn"}}),
        );
        let q = consolidate_history(&mut d, vec![old_idle, msg, running, done]);
        assert_eq!(q.len(), 1);
        assert!(q[0].ends);
    }
}
