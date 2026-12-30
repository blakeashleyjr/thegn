//! What a caller on another machine may claim in an open.
//!
//! Two `OpenSpec` fields are claims about work the compositor already did on
//! the daemon's own machine: `already_capped` (it wrapped the argv in the CPU
//! cap) and `secret_env_file_path` (it wrote a credentials file the daemon must
//! adopt and later delete). From any other machine the first would only skip
//! the daemon's cap and the second would name a path on the wrong filesystem,
//! so the transport, which is the layer that knows the caller, drops the one
//! and refuses the other before the daemon sees the request.
//!
//! The same two effects can be had by writing the argv to look like thegn's
//! own, so the transport also marks the request `remote_composed` and the
//! daemon trusts nothing it reads out of a marked argv.
//!
//! The question is where the launch was composed, not what the caller may do:
//! a same-user peer on the local socket may make both claims even when it
//! authenticates with a token ([`AuthCtx::composes_launches_here`]).

use super::auth::AuthCtx;
use super::{ActionInvokeReq, ControlError, ControlResult, OpenSpec};

const CAPPED: &str = "already_capped";
const SECRET_FILE: &str = "secret_env_file_path";

/// The one action whose args become an `OpenSpec`. Another action may give a
/// field of either name its own meaning, or ignore it.
const OPENS_A_SESSION: &str = "new-terminal";

fn secret_file_refusal() -> ControlError {
    ControlError::InvalidArgument(format!(
        "`{SECRET_FILE}` names a file on this server and is accepted only from its own user there"
    ))
}

/// Apply the rule to a `sessions.open` body.
pub(super) fn guard_spec(ctx: &AuthCtx, spec: &mut OpenSpec) -> ControlResult<()> {
    if ctx.composes_launches_here() {
        return Ok(());
    }
    if spec.secret_env_file_path.is_some() {
        return Err(secret_file_refusal());
    }
    spec.already_capped = false;
    spec.remote_composed = true;
    Ok(())
}

/// Apply the rule to an `actions.invoke` request that opens a session.
pub(super) fn guard_action(ctx: &AuthCtx, req: &mut ActionInvokeReq) -> ControlResult<()> {
    if ctx.composes_launches_here() || req.id != OPENS_A_SESSION {
        return Ok(());
    }
    req.remote_composed = true;
    let Some(args) = req.args.as_object_mut() else {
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
        assert!(thegn_core::action_authz::route(OPENS_A_SESSION).is_some());
    }

    /// A capability admitted for a remote sender has no pairing row and arrives
    /// in-process, but the launch was not composed here.
    #[test]
    fn only_a_launch_composed_here_keeps_both_claims() {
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
        let mut admitted = AuthCtx::admitted("sessions.open");
        admitted.same_user_peer = true;
        guard_spec(&admitted, &mut claims())
            .expect_err("an admitted dispatch acts for a remote sender");
        let mut owned = claims();
        guard_spec(&AuthCtx::local_admin(), &mut owned).unwrap();
        assert_eq!(owned, claims());
    }
}
