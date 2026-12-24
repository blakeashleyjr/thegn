//! Deterministic completions for the session action palette entries.

use crate::net::{NetEvent, session_actions::Invoke};

pub(super) fn result(action: Invoke) -> NetEvent {
    let result = match action.id.as_str() {
        "mark-all-read" => Ok(serde_json::json!({"ok": true})),
        "fork-session" => Ok(serde_json::json!({"forked": true, "session": action.session})),
        "open-in-ide" => Ok(serde_json::json!({"queued": true})),
        "paste-register" => Ok(serde_json::json!({"sent": true})),
        "warm-pool-increment" | "warm-pool-decrement" => Ok(serde_json::json!({"target": 3})),
        "pr-queue-add" => Ok(serde_json::json!({
            "repo_root": "/demo/repo", "number": 42, "branch": "demo", "base_branch": "main"
        })),
        "pr-queue-refresh" => Ok(serde_json::json!({
            "configured": true, "started": true, "already_running": false
        })),
        _ => Err("unsupported demo session action".into()),
    };
    NetEvent::SessionActionResult {
        req: action.req,
        id: action.id,
        result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_actions_have_plausible_demo_results() {
        let event = result(Invoke {
            id: "warm-pool-increment".into(),
            session: None,
            worktree: Some("/demo/repo".into()),
            args: crate::net::session_actions::ActionArgs::WarmPool { delta: 1 },
            req: 4,
        });
        assert!(matches!(
            event,
            NetEvent::SessionActionResult {
                req: 4,
                result: Ok(_),
                ..
            }
        ));
    }
}
