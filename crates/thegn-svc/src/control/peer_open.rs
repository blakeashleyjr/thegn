//! What a caller other than this machine's owner may claim in an open.
//!
//! Two `OpenSpec` fields are claims about work the compositor already did on
//! the daemon's own machine: `already_capped` (it wrapped the argv in the CPU
//! cap) and `secret_env_file_path` (it wrote a credentials file the daemon must
//! adopt and later delete). From any other machine the first would only skip
//! the daemon's cap and the second would name a path on the wrong filesystem,
//! so the transport, which is the layer that knows the caller, drops the one
//! and refuses the other before the daemon sees the request.

use super::auth::AuthCtx;
use super::{ControlError, ControlResult, OpenSpec};

const CAPPED: &str = "already_capped";
const SECRET_FILE: &str = "secret_env_file_path";

fn secret_file_refusal() -> ControlError {
    ControlError::InvalidArgument(format!(
        "`{SECRET_FILE}` names a file on this server and is accepted only from its local owner"
    ))
}

/// Apply the rule to a `sessions.open` body.
pub(super) fn guard_spec(ctx: &AuthCtx, spec: &mut OpenSpec) -> ControlResult<()> {
    if ctx.is_local_owner() {
        return Ok(());
    }
    if spec.secret_env_file_path.is_some() {
        return Err(secret_file_refusal());
    }
    spec.already_capped = false;
    Ok(())
}

/// Apply the rule to `actions.invoke` args, which become an `OpenSpec` for the
/// actions that open a session. No other action has a field of either name.
pub(super) fn guard_action_args(ctx: &AuthCtx, args: &mut serde_json::Value) -> ControlResult<()> {
    if ctx.is_local_owner() {
        return Ok(());
    }
    let Some(args) = args.as_object_mut() else {
        return Ok(());
    };
    if args.get(SECRET_FILE).is_some_and(|path| !path.is_null()) {
        return Err(secret_file_refusal());
    }
    args.remove(CAPPED);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::control::ScopeSet;

    /// The args guard matches by name, so a renamed `OpenSpec` field must fail
    /// here rather than pass a remote claim through.
    #[test]
    fn the_guarded_names_are_open_spec_fields() {
        let spec = serde_json::to_value(OpenSpec {
            already_capped: true,
            secret_env_file_path: Some("/state/pane.env".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(spec[CAPPED], true);
        assert_eq!(spec[SECRET_FILE], "/state/pane.env");
    }

    /// A capability admitted for a remote sender has no pairing row, but it is
    /// not the owner either.
    #[test]
    fn only_the_local_owner_keeps_both_claims() {
        let claims = || OpenSpec {
            already_capped: true,
            secret_env_file_path: Some("/state/pane.env".into()),
            ..Default::default()
        };
        guard_spec(
            &AuthCtx::scoped_token("p1", "tui", ScopeSet::parse("admin")),
            &mut claims(),
        )
        .expect_err("an admin token is still another machine");
        guard_spec(&AuthCtx::admitted("sessions.open"), &mut claims())
            .expect_err("an admitted dispatch acts for a remote sender");
        let mut owned = claims();
        guard_spec(&AuthCtx::local_admin(), &mut owned).unwrap();
        assert_eq!(owned, claims());
    }
}
