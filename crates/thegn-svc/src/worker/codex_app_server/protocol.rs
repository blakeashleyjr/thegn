//! The slice of the Codex app-server v2 protocol the worker adapter uses.
//!
//! Method names and field shapes were checked against the schema that
//! `codex app-server generate-json-schema` emits for codex-cli 0.177.4:
//! `thread/start`, `thread/name/set`, `thread/resume`, `thread/list`,
//! `thread/items/list`, `thread/archive`, `turn/start`, `turn/steer`
//! (`expectedTurnId` precondition), `turn/interrupt`, the server requests
//! `item/commandExecution/requestApproval` and `item/fileChange/requestApproval`
//! (decision `accept` / `decline`), and the notifications `turn/started`,
//! `turn/completed`, `item/completed`, `serverRequest/resolved` and
//! `thread/status/changed`.

use std::time::Duration;

use serde_json::{Value, json};
use thegn_core::worker::WorkerState;

use super::super::{EventKind, ProviderError};
use super::transport::RpcError;

pub mod method {
    pub const INITIALIZE: &str = "initialize";
    pub const INITIALIZED: &str = "initialized";
    pub const THREAD_START: &str = "thread/start";
    pub const THREAD_NAME_SET: &str = "thread/name/set";
    pub const THREAD_RESUME: &str = "thread/resume";
    pub const THREAD_LIST: &str = "thread/list";
    pub const THREAD_ITEMS_LIST: &str = "thread/items/list";
    pub const THREAD_ARCHIVE: &str = "thread/archive";
    pub const TURN_START: &str = "turn/start";
    pub const TURN_STEER: &str = "turn/steer";
    pub const TURN_INTERRUPT: &str = "turn/interrupt";

    pub const TURN_STARTED: &str = "turn/started";
    pub const TURN_COMPLETED: &str = "turn/completed";
    pub const ITEM_COMPLETED: &str = "item/completed";
    pub const SERVER_REQUEST_RESOLVED: &str = "serverRequest/resolved";
    pub const THREAD_STATUS_CHANGED: &str = "thread/status/changed";

    pub const COMMAND_APPROVAL: &str = "item/commandExecution/requestApproval";
    pub const FILE_CHANGE_APPROVAL: &str = "item/fileChange/requestApproval";
}

/// The `error.data` / turn-error code OpenAI documents for an exhausted plan
/// allowance on a shared (Sign in with ChatGPT) token.
pub const PLAN_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";

/// How long to back off after a plan-limit refusal that names no retry time.
/// The cap is weekly and set by the user, so polling sooner only burns calls.
pub const PLAN_LIMIT_BACKOFF: Duration = Duration::from_secs(60 * 60);

/// Largest summary or transcript line kept from remote text.
const MAX_TEXT: usize = 4_000;

pub fn initialize_params(version: &str) -> Value {
    json!({
        "clientInfo": { "name": "thegn", "title": "thegn", "version": version },
    })
}

pub fn text_input(text: &str) -> Value {
    json!([{ "type": "text", "text": text, "text_elements": [] }])
}

/// The stable string form of a JSON-RPC id (string ids verbatim).
pub fn id_text(id: &Value) -> String {
    match id {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

pub fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

fn clip(text: &str) -> String {
    if text.len() <= MAX_TEXT {
        return text.to_string();
    }
    let mut end = MAX_TEXT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// The transcript event for one completed thread item, or `None` for item
/// kinds the worker log does not carry (reasoning, hooks, compaction, ...).
pub fn item_event(item: &Value) -> Option<EventKind> {
    let text = match str_at(item, "/type")? {
        "userMessage" => {
            let parts: Vec<&str> = item
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|part| str_at(part, "/text"))
                .collect();
            format!("> {}", parts.join("\n"))
        }
        "agentMessage" => str_at(item, "/text")?.to_string(),
        "commandExecution" => format!("$ {}", command_text(item.get("command"))),
        "fileChange" => {
            let count = item
                .get("changes")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            format!("edited {count} file(s)")
        }
        _ => return None,
    };
    Some(EventKind::Output(clip(&text)))
}

fn command_text(command: Option<&Value>) -> String {
    match command {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::from("(command)"),
    }
}

/// A short, display-only summary of an approval request. The text came from
/// the remote worker and is untrusted.
pub fn approval_summary(method: &str, params: &Value) -> String {
    let reason = str_at(params, "/reason").map(|r| format!(" ({r})"));
    let head = match method {
        method::COMMAND_APPROVAL => format!("run `{}`", command_text(params.get("command"))),
        method::FILE_CHANGE_APPROVAL => String::from("apply file changes"),
        other => format!("approve {other}"),
    };
    clip(&format!("{head}{}", reason.unwrap_or_default()))
}

/// Whether a server request is an approval the worker surfaces.
pub fn is_approval(method: &str) -> bool {
    matches!(
        method,
        method::COMMAND_APPROVAL | method::FILE_CHANGE_APPROVAL
    )
}

/// The reply body for an approval decision.
pub fn approval_reply(allow: bool) -> Value {
    json!({ "decision": if allow { "accept" } else { "decline" } })
}

/// The worker state a finished turn leaves the worker in. An interrupted turn
/// leaves it running: the thread waits for the next `send`.
pub fn turn_end_state(status: &str) -> WorkerState {
    match status {
        "completed" => WorkerState::Completed,
        "failed" => WorkerState::Failed,
        _ => WorkerState::Running,
    }
}

/// Whether a failed turn hit the plan allowance.
pub fn is_plan_limit(error: &Value) -> bool {
    let info = error.get("codexErrorInfo");
    let info_hit = matches!(
        info.and_then(Value::as_str),
        Some("usageLimitExceeded" | "rateLimitExceeded")
    );
    info_hit || error.to_string().contains(PLAN_LIMIT_CODE)
}

/// The worker state for a listed thread with no local tracking.
pub fn listed_thread_state(thread: &Value) -> WorkerState {
    match str_at(thread, "/status/type") {
        Some("systemError") => WorkerState::Failed,
        _ => match last_turn_status(thread) {
            Some(status) => turn_end_state(status),
            None => WorkerState::Running,
        },
    }
}

pub fn last_turn_status(thread: &Value) -> Option<&str> {
    thread
        .get("turns")
        .and_then(Value::as_array)
        .and_then(|turns| turns.last())
        .and_then(|turn| str_at(turn, "/status"))
}

/// Map a transport or JSON-RPC failure to the provider error taxonomy.
pub fn classify(error: RpcError) -> ProviderError {
    match error {
        RpcError::Transport(detail) => ProviderError::Transient(detail),
        RpcError::Remote {
            code,
            message,
            data,
        } => {
            let data_text = data.as_ref().map(Value::to_string).unwrap_or_default();
            let lower = format!("{message} {data_text}").to_ascii_lowercase();
            if code == 429 || lower.contains(PLAN_LIMIT_CODE) {
                let retry_after = data
                    .as_ref()
                    .and_then(|d| d.get("retryAfterSeconds"))
                    .and_then(Value::as_u64)
                    .map_or(PLAN_LIMIT_BACKOFF, Duration::from_secs);
                ProviderError::RateLimited { retry_after }
            } else if lower.contains("not found")
                || lower.contains("no such thread")
                || lower.contains("no rollout found for thread id")
            {
                ProviderError::NotFound
            } else if code == 401 || lower.contains("unauthorized") {
                ProviderError::Refused(
                    "plan token rejected; renew it, restart the app-server and resume".into(),
                )
            } else {
                ProviderError::Refused(message)
            }
        }
    }
}
