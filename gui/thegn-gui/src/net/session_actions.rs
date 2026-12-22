//! Payloads for the existing daemon action invocation route.

#[derive(Clone, Debug, PartialEq)]
pub struct Invoke {
    pub id: String,
    pub session: Option<String>,
    pub worktree: Option<String>,
    pub args: serde_json::Value,
    pub req: u64,
}

pub fn body(action: &Invoke) -> serde_json::Value {
    serde_json::json!({
        "id": action.id,
        "session": action.session,
        "worktree": action.worktree,
        "args": action.args,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invocation_keeps_the_action_target_and_arguments() {
        let action = Invoke {
            id: "warm-pool-increment".into(),
            session: None,
            worktree: Some("/repo/wt".into()),
            args: serde_json::json!({"delta": 1}),
            req: 9,
        };
        let value = body(&action);
        assert_eq!(value["id"], "warm-pool-increment");
        assert_eq!(value["worktree"], "/repo/wt");
        assert_eq!(value["args"]["delta"], 1);
    }
}
