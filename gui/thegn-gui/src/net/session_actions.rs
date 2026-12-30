//! Payloads for the existing daemon action invocation route.

use serde::Serialize;
use thegn_proto::control_dto::ActionInvokeReq;

/// The arguments of the catalog actions the GUI invokes. The target (worktree,
/// session) travels beside them in [`Invoke`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ActionArgs {
    /// An action that takes none: `{}`.
    Empty {},
    /// `pool.target_adjust`'s signed step.
    WarmPool { delta: i64 },
    /// `worktrees.sandbox_profile_set`, pinning a profile.
    PinProfile { profile: &'static str },
    /// `worktrees.sandbox_profile_set`, clearing the pin.
    ClearProfile { clear: bool },
}

impl ActionArgs {
    /// The wire value.
    pub fn to_value(&self) -> serde_json::Value {
        // Strings, integers and booleans always serialize.
        serde_json::to_value(self).unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Invoke {
    pub id: String,
    pub session: Option<String>,
    pub worktree: Option<String>,
    pub args: ActionArgs,
    pub req: u64,
}

pub fn body(action: &Invoke) -> ActionInvokeReq {
    ActionInvokeReq {
        id: action.id.clone(),
        worktree: action.worktree.clone(),
        session: action.session.clone(),
        path: None,
        args: action.args.to_value(),
        remote_composed: false,
    }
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
            args: ActionArgs::WarmPool { delta: 1 },
            req: 9,
        };
        let value = body(&action);
        assert_eq!(value.id, "warm-pool-increment");
        assert_eq!(value.worktree.as_deref(), Some("/repo/wt"));
        assert_eq!((value.session, value.path), (None, None));
        assert_eq!(value.args, serde_json::json!({"delta": 1}));
    }

    #[test]
    fn every_argument_shape_serializes_as_the_daemon_reads_it() {
        for (args, want) in [
            (ActionArgs::Empty {}, serde_json::json!({})),
            (
                ActionArgs::WarmPool { delta: -1 },
                serde_json::json!({"delta": -1}),
            ),
            (
                ActionArgs::PinProfile { profile: "sealed" },
                serde_json::json!({"profile": "sealed"}),
            ),
            (
                ActionArgs::ClearProfile { clear: true },
                serde_json::json!({"clear": true}),
            ),
        ] {
            assert_eq!(args.to_value(), want);
        }
    }
}
