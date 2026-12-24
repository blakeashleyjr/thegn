//! Wording and redaction for the Lead control-call log (`lead_events`): what
//! `thegn lead log` and the Lead footer say about one call, and what of its
//! arguments may be stored. Pure; the table lives in `db_lead_events`.

use serde_json::{Value, json};

/// Redacted arguments larger than this are not stored.
pub const ARGS_MAX_BYTES: usize = 2048;
/// The longest refusal text stored, in characters.
pub const REFUSAL_MAX_CHARS: usize = 512;
/// The longest resource name [`describe`] shows, in characters.
const RESOURCE_MAX_CHARS: usize = 32;
/// An identifier longer than this is stored as its size only.
const IDENTIFIER_MAX_BYTES: usize = 256;

/// Argument names whose string values say what a call acted on. Every other
/// string is free text or unknown, so only its size (or digest) is stored.
const IDENTIFIER_KEYS: &[&str] = &[
    "account",
    "agent",
    "autonomy",
    "billing",
    "branch",
    "commit_sha",
    "effort",
    "env",
    "id",
    "issue_id",
    "kind",
    "model",
    "name",
    "placement",
    "provider",
    "repo",
    "session",
    "stage",
    "state",
    "status",
    "worktree",
];

/// Free-text arguments stored as a length and digest, so two calls that sent
/// the same text can be matched. Terminal input is never digested: it is often
/// short enough to guess from a digest.
const DIGEST_KEYS: &[&str] = &["body", "message", "prompt"];

/// Redact one call's arguments for storage: identifiers, numbers and flags are
/// kept, free text becomes a digest, environments become a count and any other
/// string becomes its size. `None` when the result exceeds [`ARGS_MAX_BYTES`].
pub fn redact_args(args: &Value) -> Option<String> {
    let mut redacted = args.clone();
    redact_value("", &mut redacted);
    let text = redacted.to_string();
    (text.len() <= ARGS_MAX_BYTES).then_some(text)
}

fn redact_value(key: &str, value: &mut Value) {
    let vars = match &*value {
        Value::Object(vars) if key == "env" => Some(vars.len()),
        Value::Array(vars) if key == "env" => Some(vars.len()),
        _ => None,
    };
    if let Some(count) = vars {
        *value = json!(format!("<{count} vars>"));
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                redact_value(key, value);
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_value(key, item);
            }
        }
        Value::String(text) => {
            *text = if DIGEST_KEYS.contains(&key) {
                crate::mcp::state::text_digest(text)
            } else if IDENTIFIER_KEYS.contains(&key) && text.len() <= IDENTIFIER_MAX_BYTES {
                crate::log_redact::redact_text(text)
            } else {
                format!("<{} bytes>", text.len())
            };
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// The refusal or failure text to store: secret shapes masked, control
/// characters dropped, bounded.
pub fn clean_refusal(text: &str) -> String {
    crate::info_model::clean(&crate::log_redact::redact_text(text), REFUSAL_MAX_CHARS)
}

/// One call in plain words ("opened worker x"), never a dotted capability id.
/// A call that did not go through is prefixed "refused: " or "failed: ".
pub fn describe(cap: &str, resource: &str, outcome: &str) -> String {
    // (what happened, how the resource joins it)
    let phrase = match cap {
        "workers.spawn" => Some(("opened worker", " ")),
        "workers.send" => Some(("messaged worker", " ")),
        "workers.interrupt" => Some(("interrupted worker", " ")),
        "workers.cancel" => Some(("cancelled worker", " ")),
        "workers.collect" => Some(("collected worker", " ")),
        "agents.run" => Some(("started a lane", " for ")),
        "sessions.open" => Some(("opened agent", " in ")),
        "sessions.input" => Some(("answered session", " ")),
        "sessions.kill" => Some(("stopped session", " ")),
        "issues.comment" => Some(("commented", " on ")),
        "issues.create" => Some(("filed an issue", " in ")),
        "issues.update" => Some(("updated issue", " ")),
        "dispatches.put" => Some(("recorded dispatch", " ")),
        "approvals.request" => Some(("asked for approval", " in ")),
        "automations.put" => Some(("wrote rule", " ")),
        "automations.rm" => Some(("removed rule", " ")),
        "automations.enable" => Some(("switched rule", " ")),
        "automations.pause" => Some(("paused automations", " ")),
        "notifications.ack" => Some(("cleared notifications", " ")),
        "notify.push" => Some(("notified you", " about ")),
        "lead.wake" => Some(("woke the Lead", " ")),
        _ => None,
    };
    let (mut text, joiner) = match phrase {
        Some((words, joiner)) => (words.to_string(), joiner),
        None => (cap.replace(['.', '_'], " "), " "),
    };
    // A path is named by its last component.
    let short = resource
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let short = crate::info_model::clean(short, RESOURCE_MAX_CHARS);
    if !short.is_empty() {
        text.push_str(joiner);
        text.push_str(&short);
    }
    match outcome {
        "ok" => text,
        "error" => format!("failed: {text}"),
        _ => format!("refused: {text}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_workers_spawn_reads_opened_worker() {
        assert_eq!(
            describe("workers.spawn", "/w/repo/x", "ok"),
            "opened worker x"
        );
        assert_eq!(describe("workers.spawn", "", "ok"), "opened worker");
        assert_eq!(
            describe("sessions.open", "/w/x/", "ok"),
            "opened agent in x"
        );
    }

    #[test]
    fn describe_marks_calls_that_did_not_go_through() {
        assert_eq!(
            describe("workers.spawn", "/w/x", "lead_confined"),
            "refused: opened worker x"
        );
        assert_eq!(
            describe("workers.spawn", "/w/x", "error"),
            "failed: opened worker x"
        );
    }

    #[test]
    fn describe_never_emits_dotted_ids() {
        for cap in crate::capability::CATALOG {
            let id = cap.id.as_str();
            let text = describe(id, "", "ok");
            assert!(!text.contains('.') && !text.contains('_'), "{id}: {text}");
        }
    }

    #[test]
    fn redact_args_digests_prompt_and_counts_env() {
        let args = json!({
            "worktree": "/w/x", "prompt": "secret plan", "budget_usd": 2,
            "agent": {"agent": "coder", "prompt": "nested plan"},
            "argv": ["run", "--token=ghp_x"],
        });
        let text = redact_args(&args).unwrap();
        for hidden in ["secret plan", "nested plan", "ghp_x", "--token"] {
            assert!(!text.contains(hidden), "{text}");
        }
        assert!(text.contains("sha256:"), "{text}");
        assert!(text.contains("/w/x") && text.contains("coder"), "{text}");

        for env in [json!({"TOKEN": "ghp_x"}), json!([["TOKEN", "ghp_x"]])] {
            let text = redact_args(&json!({ "env": env })).unwrap();
            assert_eq!(text, r#"{"env":"<1 vars>"}"#);
        }
        // A worker's `env` is the name of a configured environment.
        assert_eq!(
            redact_args(&json!({"env": "cloud"})).unwrap(),
            r#"{"env":"cloud"}"#
        );
    }

    #[test]
    fn redact_args_never_digests_input_and_drops_oversized_args() {
        assert_eq!(
            redact_args(&json!({"text": "hunter2", "b64": "aHVudGVyMg=="})).unwrap(),
            r#"{"text":"<7 bytes>","b64":"<12 bytes>"}"#
        );
        let many: Vec<u32> = (0..ARGS_MAX_BYTES as u32).collect();
        assert_eq!(redact_args(&json!({ "ids": many })), None);
    }

    #[test]
    fn clean_refusal_is_one_bounded_line() {
        let text = clean_refusal(&format!("lead-confined: no\n\u{1b}[31m{}", "x".repeat(900)));
        assert!(text.starts_with("lead-confined: no"));
        assert!(!text.chars().any(char::is_control));
        assert_eq!(text.chars().count(), REFUSAL_MAX_CHARS);
    }
}
