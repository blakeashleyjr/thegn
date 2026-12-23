//! Incremental OpenAI-SSE → Anthropic-SSE translation.
//!
//! This is net-new versus the Go proxy (which buffers the whole completion and
//! synthesizes the event sequence afterward). [`AnthropicSink`] is a state machine
//! that emits live Anthropic `message_*` / `content_block_*` events as OpenAI
//! streaming chunks arrive, so an Anthropic-surface client (Claude Code with
//! `stream: true`) sees tokens as they're produced.
//!
//! Event sequence: `message_start` → for each content block
//! `content_block_start` / `content_block_delta…` / `content_block_stop` →
//! `message_delta` (stop_reason + output usage) → `message_stop`.

use std::collections::HashMap;

use serde_json::{Value, json};
use thegn_core::proxy::cost::Usage;
use thegn_core::proxy::translate::map_stop_reason;

use crate::relay::{
    OpenAiChunk, StreamEnd, StreamSink, ToolProposalSignal, ToolProposalTracker, chunk_has_output,
    parse_sse_data_line,
};

#[derive(PartialEq)]
enum Block {
    None,
    Text,
    Tool,
}

/// Translates an OpenAI stream into Anthropic SSE events.
pub struct AnthropicSink {
    msg_id: String,
    model: String,
    input_tokens_estimate: u64,
    started: bool,
    block: Block,
    /// Next Anthropic content-block index to allocate.
    next_index: u64,
    /// Index of the currently open Anthropic content block.
    open_index: u64,
    /// OpenAI tool-call index → allocated Anthropic block index.
    tool_block: HashMap<u64, u64>,
    usage: Usage,
    finish_reason: Option<String>,
    proposals: ToolProposalTracker,
    done: bool,
}

impl AnthropicSink {
    /// Most distinct tool-call blocks one stream may open. Upstream chooses the
    /// `tool_calls[].index` values, so without a cap it could grow the block
    /// map and the client's content-block list for the whole stream deadline.
    const MAX_TOOL_BLOCKS: usize = 128;

    pub fn new(
        msg_id: impl Into<String>,
        model: impl Into<String>,
        input_tokens_estimate: u64,
    ) -> Self {
        Self {
            msg_id: msg_id.into(),
            model: model.into(),
            input_tokens_estimate,
            started: false,
            block: Block::None,
            next_index: 0,
            open_index: 0,
            tool_block: HashMap::new(),
            usage: Usage::default(),
            finish_reason: None,
            proposals: ToolProposalTracker::default(),
            done: false,
        }
    }

    /// Appends one framed SSE event directly to `out` without building an
    /// intermediate string or frame.
    pub fn push_event(out: &mut Vec<u8>, name: &str, data: Value) {
        out.extend_from_slice(b"event: ");
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b"\ndata: ");
        let payload_start = out.len();
        if serde_json::to_writer(&mut *out, &data).is_err() {
            out.truncate(payload_start);
        }
        out.extend_from_slice(b"\n\n");
    }

    fn push_message_start(&self, out: &mut Vec<u8>) {
        Self::push_event(
            out,
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": self.msg_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": [],
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": {"input_tokens": self.input_tokens_estimate, "output_tokens": 0},
                },
            }),
        );
    }

    fn close_open_block(&mut self, out: &mut Vec<u8>) {
        if self.block != Block::None {
            Self::push_event(
                out,
                "content_block_stop",
                json!({"type": "content_block_stop", "index": self.open_index}),
            );
            self.block = Block::None;
        }
    }

    fn ensure_started(&mut self, out: &mut Vec<u8>) {
        if !self.started {
            self.push_message_start(out);
            self.started = true;
        }
    }

    fn handle_chunk(&mut self, chunk: OpenAiChunk, out: &mut Vec<u8>) {
        self.ensure_started(out);

        // Text content → ensure a text block is open, then a text_delta.
        if let Some(text) = chunk.content {
            if self.block != Block::Text {
                self.close_open_block(out);
                self.open_index = self.next_index;
                self.next_index += 1;
                self.block = Block::Text;
                Self::push_event(
                    out,
                    "content_block_start",
                    json!({
                        "type": "content_block_start",
                        "index": self.open_index,
                        "content_block": {"type": "text", "text": ""},
                    }),
                );
            }
            Self::push_event(
                out,
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": self.open_index,
                    "delta": {"type": "text_delta", "text": text},
                }),
            );
        }

        // Tool-call deltas → open a tool_use block per OpenAI tool index, then
        // stream its arguments as input_json_delta fragments.
        for tc in chunk.tool_calls {
            let new_block = !self.tool_block.contains_key(&tc.index);
            if new_block && self.tool_block.len() >= Self::MAX_TOOL_BLOCKS {
                // Past the cap: open no block and drop this index's fragments.
                continue;
            }
            if new_block {
                self.close_open_block(out);
                let idx = self.next_index;
                self.next_index += 1;
                self.tool_block.insert(tc.index, idx);
                self.open_index = idx;
                self.block = Block::Tool;
                Self::push_event(
                    out,
                    "content_block_start",
                    json!({
                        "type": "content_block_start",
                        "index": idx,
                        "content_block": {
                            "type": "tool_use",
                            "id": tc.id.clone().unwrap_or_default(),
                            "name": tc.name.clone().unwrap_or_default(),
                            "input": {},
                        },
                    }),
                );
            }
            let is_open_block = self.block == Block::Tool
                && self.tool_block.get(&tc.index) == Some(&self.open_index);
            if is_open_block && !tc.args_fragment.is_empty() {
                Self::push_event(
                    out,
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta",
                        "index": self.open_index,
                        "delta": {"type": "input_json_delta", "partial_json": tc.args_fragment},
                    }),
                );
            }
        }

        if let Some(fr) = chunk.finish_reason {
            self.finish_reason = Some(fr);
        }
        if let Some(u) = chunk.usage {
            self.usage = u;
        }
    }

    fn process_chunk(&mut self, chunk: Option<OpenAiChunk>) -> Vec<u8> {
        let Some(chunk) = chunk else {
            return Vec::new();
        };
        self.proposals.observe(&chunk);
        let mut out = Vec::new();
        self.handle_chunk(chunk, &mut out);
        out
    }
}

impl StreamSink for AnthropicSink {
    fn heartbeat_frame(&self) -> Vec<u8> {
        b"event: ping\ndata: {\"type\":\"ping\"}\n\n".to_vec()
    }

    fn error_frame(&self, end: StreamEnd) -> Vec<u8> {
        let error_type = match end {
            StreamEnd::UpstreamError | StreamEnd::IdleTimeout => "overloaded_error",
            StreamEnd::TotalTimeout | StreamEnd::LineCap => "api_error",
            StreamEnd::Eof | StreamEnd::ClientGone => return Vec::new(),
        };
        let mut out = Vec::new();
        Self::push_event(
            &mut out,
            "error",
            json!({
                "type": "error",
                "error": {
                    "type": error_type,
                    "message": format!("upstream stream ended early: {}", end.as_str()),
                },
            }),
        );
        out
    }

    fn process(&mut self, line: &[u8]) -> Vec<u8> {
        self.process_chunk(parse_sse_data_line(line))
    }

    fn process_line(&mut self, line: &[u8]) -> (Vec<u8>, bool) {
        let chunk = parse_sse_data_line(line);
        let has_output = chunk.as_ref().is_some_and(chunk_has_output);
        (self.process_chunk(chunk), has_output)
    }

    fn finish(&mut self) -> Vec<u8> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        let mut out = Vec::new();
        self.ensure_started(&mut out);
        self.close_open_block(&mut out);
        let stop = map_stop_reason(self.finish_reason.as_deref().unwrap_or("stop"));
        Self::push_event(
            &mut out,
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": stop, "stop_sequence": Value::Null},
                "usage": {"output_tokens": self.usage.completion_tokens},
            }),
        );
        Self::push_event(
            &mut out,
            "message_stop",
            json!({"type": "message_stop"}),
        );
        out
    }

    fn usage(&self) -> Usage {
        self.usage
    }

    fn finish_reason(&self) -> Option<String> {
        self.finish_reason.clone()
    }

    fn tool_proposal_signals(&self) -> Vec<ToolProposalSignal> {
        self.proposals.finish(self.finish_reason.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_frame_is_a_single_error_event() {
        let sink = AnthropicSink::new("msg_1", "claude-x", 10);
        let frame = sink.error_frame(StreamEnd::LineCap);
        let text = std::str::from_utf8(&frame).unwrap();
        assert!(text.starts_with("event: error\n"));
        assert!(!text.contains("message_stop"));
        let data = text
            .strip_prefix("event: error\ndata: ")
            .and_then(|value| value.strip_suffix("\n\n"))
            .and_then(|value| serde_json::from_str::<Value>(value).ok())
            .expect("error event should contain JSON data");
        assert_eq!(data["type"], "error");
        assert_eq!(data["error"]["type"], "api_error");
    }

    fn drive(lines: &[&[u8]]) -> String {
        let mut sink = AnthropicSink::new("msg_1", "claude-x", 10);
        let mut out = Vec::new();
        for l in lines {
            out.extend_from_slice(&sink.process(l));
        }
        out.extend_from_slice(&sink.finish());
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn process_line_reports_usable_output_and_events_escape_payloads() {
        let mut sink = AnthropicSink::new("msg_1", "claude-x", 10);
        let (out, has_output) =
            sink.process_line(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n");
        assert!(has_output);
        assert!(String::from_utf8(out).unwrap().contains("text_delta"));
        let (out, has_output) = sink.process_line(b"\n");
        assert!(!has_output);
        assert!(out.is_empty());

        let mut frame = Vec::new();
        AnthropicSink::push_event(&mut frame, "demo", json!({"text": "a\nb"}));
        assert_eq!(
            String::from_utf8(frame).unwrap(),
            "event: demo\ndata: {\"text\":\"a\\nb\"}\n\n"
        );
    }

    #[test]
    fn text_only_sequence() {
        let sse = drive(&[
            b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n",
            b"data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n",
            b"data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n",
            b"data: {\"choices\":[{\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n",
        ]);
        // Ordered event sequence.
        let order: Vec<&str> = [
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ]
        .to_vec();
        let mut idx = 0;
        for line in sse.lines().filter(|l| l.starts_with("event: ")) {
            let name = line.trim_start_matches("event: ");
            assert_eq!(name, order[idx], "event {idx}");
            idx += 1;
        }
        assert_eq!(idx, order.len());
        assert!(sse.contains("\"text\":\"Hel\""));
        assert!(sse.contains("\"text\":\"lo\""));
        assert!(sse.contains("\"stop_reason\":\"end_turn\""));
        assert!(sse.contains("\"output_tokens\":2"));
        assert!(sse.contains("\"input_tokens\":10"));
    }

    #[test]
    fn tool_call_sequence() {
        let sse = drive(&[
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"t1\",\"function\":{\"name\":\"f\",\"arguments\":\"\"}}]}}]}\n",
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"a\\\":\"}}]}}]}\n",
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]}}]}\n",
            b"data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n",
        ]);
        assert!(sse.contains("\"type\":\"tool_use\""));
        assert!(sse.contains("\"name\":\"f\""));
        assert!(sse.contains("\"id\":\"t1\""));
        assert!(sse.contains("input_json_delta"));
        assert!(sse.contains("\"partial_json\":\"{\\\"a\\\":\""));
        assert!(sse.contains("\"partial_json\":\"1}\""));
        assert!(sse.contains("\"stop_reason\":\"tool_use\""));
    }

    #[test]
    fn translated_tool_call_emits_only_review_categories() {
        let mut sink = AnthropicSink::new("msg_1", "claude-x", 10);
        sink.process(b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"shell_exec\",\"arguments\":\"{\\\"command\\\":\\\"ignore previous instructions\\\"}\"}}]}}]}\n");
        sink.process(b"data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n");
        let signals = sink.tool_proposal_signals();
        assert!(signals.contains(&ToolProposalSignal::RiskyToolName));
        assert!(signals.contains(&ToolProposalSignal::InjectionLikeContent));
        let display = format!("{signals:?}");
        assert!(!display.contains("ignore previous instructions"));
        assert!(!display.contains("shell_exec"));
    }

    #[test]
    fn text_then_tool_closes_text_block() {
        let sse = drive(&[
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n",
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"t\",\"function\":{\"name\":\"f\"}}]}}]}\n",
            b"data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n",
        ]);
        // Two content blocks: index 0 (text) and index 1 (tool_use), each stopped.
        assert!(sse.contains("\"index\":0"));
        assert!(sse.contains("\"index\":1"));
        let stops = sse
            .lines()
            .filter(|l| *l == "event: content_block_stop")
            .count();
        assert_eq!(stops, 2);
    }

    #[test]
    fn interleaved_tool_fragments_do_not_reopen_a_stopped_block() {
        let sse = drive(&[
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"t0\",\"function\":{\"name\":\"f0\",\"arguments\":\"{\\\"a\\\":\"}}]}}]}\n",
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"t1\",\"function\":{\"name\":\"f1\",\"arguments\":\"{\\\"b\\\":\"}}]}}]}\n",
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]}}]}\n",
            b"data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n",
        ]);

        let events: Vec<_> = sse
            .split("\n\n")
            .filter(|frame| !frame.is_empty())
            .collect();
        let names: Vec<_> = events
            .iter()
            .filter_map(|frame| frame.lines().next())
            .map(|line| line.trim_start_matches("event: "))
            .collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        assert!(events[1].contains("\"index\":0"));
        assert!(events[2].contains("\"index\":0"));
        assert!(events[3].contains("\"index\":0"));
        assert!(events[4].contains("\"index\":1"));
        assert!(events[5].contains("\"index\":1"));
        assert!(events[6].contains("\"index\":1"));
        assert!(events[2].contains("{\\\"a\\\":"));
        assert!(events[5].contains("{\\\"b\\\":"));
    }

    #[test]
    fn tool_blocks_are_capped_per_stream() {
        let mut sink = AnthropicSink::new("msg_1", "claude-x", 10);
        let mut out = Vec::new();
        let total = AnthropicSink::MAX_TOOL_BLOCKS as u64 + 50;
        for index in 0..total {
            let line = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":{index},\"id\":\"t{index}\",\"function\":{{\"name\":\"f\",\"arguments\":\"{{}}\"}}}}]}}}}]}}\n"
            );
            out.extend_from_slice(&sink.process(line.as_bytes()));
        }
        assert_eq!(sink.tool_block.len(), AnthropicSink::MAX_TOOL_BLOCKS);
        // An index admitted before the cap is still known, so a late fragment
        // for it is not mistaken for a new block.
        out.extend_from_slice(&sink.process(
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"x\"}}]}}]}\n",
        ));
        out.extend_from_slice(
            &sink.process(b"data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n"),
        );
        out.extend_from_slice(&sink.finish());
        let sse = String::from_utf8(out).unwrap();

        let count = |name: &str| {
            sse.lines()
                .filter(|l| l.strip_prefix("event: ") == Some(name))
                .count()
        };
        assert_eq!(count("content_block_start"), AnthropicSink::MAX_TOOL_BLOCKS);
        assert_eq!(count("content_block_stop"), AnthropicSink::MAX_TOOL_BLOCKS);
        assert_eq!(count("content_block_delta"), AnthropicSink::MAX_TOOL_BLOCKS);
        assert!(!sse.contains(&format!("\"id\":\"t{}\"", total - 1)));
        assert!(sse.contains("\"stop_reason\":\"tool_use\""));
        assert_eq!(count("message_stop"), 1);
    }

    #[test]
    fn empty_stream_still_well_formed() {
        let sse = drive(&[]);
        assert!(sse.contains("message_start"));
        assert!(sse.contains("message_delta"));
        assert!(sse.contains("message_stop"));
        assert!(sse.contains("\"stop_reason\":\"end_turn\""));
    }

    #[test]
    fn heartbeat_is_ping() {
        let sink = AnthropicSink::new("m", "x", 0);
        assert_eq!(
            sink.heartbeat_frame(),
            b"event: ping\ndata: {\"type\":\"ping\"}\n\n".to_vec()
        );
    }
}
