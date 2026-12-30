//! How the driver makes control calls: a deadline per kind of call, and the
//! two rules the client library leaves to its caller.
//!
//! **Deadlines are the library's.** Each call hands `thegn_client` a
//! [`CallOptions`] timeout chosen by [`Budget`]; the library enforces it on
//! every transport and, for a mutation that timed out, answers
//! [`ClientError::OutcomeUnknown`] instead of a plain timeout. The driver has
//! no timers of its own for HTTP calls.
//!
//! **A READ that is rate-limited is repeated** (`read`): the daemon said
//! "come back in a moment", so the driver waits the advertised time (clamped)
//! and asks again, up to [`MAX_READ_RETRIES`] times, telling the app each
//! second how long is left ([`NetEvent::Throttled`]). A keyed mutation may be
//! repeated once with the same key after a lost response; unkeyed mutations
//! are never repeated. Where a result channel carries only text, the driver
//! announces a lost reply itself (`announce_unknown`); where it carries a
//! `MutationError`, the error already says so.

use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use thegn_client::api::{self, ApiRequest};
use thegn_client::{CallOptions, Client, ClientError};

use super::Ctx;
use crate::net::fault::{Fault, MAX_READ_RETRIES, is_outcome_unknown};
use crate::net::{Affects, NetEvent};
use crate::platform::sleep;

/// The kinds of call, by how long each may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Budget {
    /// A list, a status or a log: answered from the daemon's cache or one
    /// short command.
    Read,
    /// A workspace search or a replacement preview.
    Search,
    /// A change that is quick when it works: marking read, a binding, a kill.
    Quick,
    /// Opening a session or a launch, a CI request, a worktree change, a
    /// catalog action: the daemon starts processes or talks to a provider.
    Slow,
    /// A git mutation: the daemon's own deadline plus time for the answer to
    /// get back.
    Git,
}

/// The daemon's deadline for one git operation.
pub const DAEMON_GIT_DEADLINE: Duration = Duration::from_secs(15 * 60);

impl Budget {
    /// How long the library waits for the answer.
    pub const fn timeout(self) -> Duration {
        match self {
            Self::Read => Duration::from_secs(15),
            Self::Search => Duration::from_secs(25),
            Self::Quick => Duration::from_secs(20),
            Self::Slow => Duration::from_secs(60),
            Self::Git => Duration::from_secs(DAEMON_GIT_DEADLINE.as_secs() + 30),
        }
    }

    fn options(self, idempotency_key: Option<String>) -> CallOptions {
        CallOptions {
            timeout: Some(self.timeout()),
            idempotency_key,
        }
    }
}

/// [`once`] for a request built by [`thegn_client::api`]: the answer decoded.
/// A request that could not be built is that error, and nothing is sent.
pub(super) async fn once_typed<R: DeserializeOwned>(
    ctx: &Ctx,
    req: Result<ApiRequest<R>, ClientError>,
    budget: Budget,
) -> Result<R, ClientError> {
    let req = req?;
    let reply = once(ctx, req.method, req.path.clone(), req.body.as_ref(), budget).await?;
    req.decode(reply)
}

/// [`read`] for a request built by [`thegn_client::api`]: the answer decoded.
pub(super) async fn read_typed<R: DeserializeOwned>(
    ctx: &Ctx,
    what: &str,
    req: Result<ApiRequest<R>, ClientError>,
    budget: Budget,
) -> Result<R, ClientError> {
    let req = req?;
    let (path, body) = (req.path.clone(), req.body.as_ref());
    let reply = read(ctx, what, req.method, path, body, budget).await?;
    req.decode(reply)
}

/// One logical call under `budget`, with at most one same-key replay.
async fn once(
    ctx: &Ctx,
    method: &'static str,
    path: String,
    body: Option<&Value>,
    budget: Budget,
) -> Result<Value, ClientError> {
    let mutating = thegn_client::is_mutating_request(method, &path);
    let capability = path.clone();
    let keyed = mutating && ctx.idempotency_v1.get() && keyed_route(method, &path);
    let key = keyed.then(Client::new_idempotency_key).and_then(Result::ok);
    let can_retry = key.is_some();
    let retry_key = key.clone();
    let first = ctx
        .client
        .call_json_with(method, path.clone(), body, budget.options(key))
        .await;
    if can_retry
        && matches!(
            &first,
            Err(ClientError::Transport(_) | ClientError::OutcomeUnknown { .. })
        )
    {
        let retried = ctx
            .client
            .call_json_with(method, path.clone(), body, budget.options(retry_key))
            .await;
        return match retried {
            Err(ClientError::Transport(_) | ClientError::Connect(_)) => {
                Err(ClientError::OutcomeUnknown { capability })
            }
            Err(ClientError::Http { status, code, .. })
                if !settles_the_first(status, code.as_deref()) =>
            {
                Err(ClientError::OutcomeUnknown { capability })
            }
            other => other,
        };
    }
    match first {
        // The request was written and the connection broke before the answer:
        // the daemon may have applied it, exactly as if it had timed out.
        Err(ClientError::Transport(_)) if mutating => {
            Err(ClientError::OutcomeUnknown { capability })
        }
        other => other,
    }
}

/// Whether a refused same-key replay says how the FIRST request ended. The
/// daemon records and replays an answer for a key only outside these statuses
/// (`thegn_core::idempotency::classify_reply`): it refuses a token, a scope or a
/// rate before it looks the key up, and a gateway (which sends no code) never
/// asks it. Such a refusal is about the replay alone, so the first request may
/// still have been applied.
fn settles_the_first(status: u16, code: Option<&str>) -> bool {
    !matches!(status, 401 | 403 | 408 | 429 | 500..=599)
        && !matches!(code, None | Some("in_progress" | "outcome_unknown"))
}

/// Only routes marked `by-key` in `test/mutating-verbs.tsv` may be replayed.
/// Dynamic catalog dispatch is excluded because its target determines whether
/// a specific action supports keys.
fn keyed_route(method: &str, path: &str) -> bool {
    let route = path.split('?').next().unwrap_or(path);
    method == "POST"
        && ["launch.open", "ci.rerun", "git.sync"]
            .iter()
            .any(|cap| api::route_path(cap) == Some(route))
}

/// Tell the app a mutation's reply was lost, if `e` says so. Sent BEFORE the
/// request's own result event.
pub(super) fn announce_unknown(ctx: &Ctx, e: &ClientError, affects: Affects, what: &str) {
    if is_outcome_unknown(e) {
        ctx.sink.send(NetEvent::OutcomeUnknown {
            affects,
            what: what.to_owned(),
        });
    }
}

/// The delay a rate-limited read waits, when the error carries one. The client
/// library does not yet hand the envelope's `retry_after_ms` up with the
/// error, so the daemon's own default applies; one line changes when it does.
fn advertised_retry_after(_e: &ClientError) -> Option<u64> {
    None
}

/// A read under `budget`, repeated after a rate limit. `what` names it for
/// the countdown the user sees.
async fn read(
    ctx: &Ctx,
    what: &str,
    method: &'static str,
    path: String,
    body: Option<&Value>,
    budget: Budget,
) -> Result<Value, ClientError> {
    let mut attempt = 0;
    loop {
        let result = once(ctx, method, path.clone(), body, budget).await;
        let Err(e) = &result else { return result };
        let Fault::RateLimited { retry_after } =
            Fault::classify(code_of(e), status_of(e), advertised_retry_after(e))
        else {
            return result;
        };
        if attempt >= MAX_READ_RETRIES {
            return result;
        }
        attempt += 1;
        countdown(ctx, what, retry_after, attempt).await;
    }
}

fn code_of(e: &ClientError) -> Option<&str> {
    match e {
        ClientError::Http { code, .. } => code.as_deref(),
        _ => None,
    }
}

fn status_of(e: &ClientError) -> Option<u16> {
    match e {
        ClientError::Http { status, .. } => Some(*status),
        _ => None,
    }
}

/// Wait out `total`, telling the app the time left once a second.
async fn countdown(ctx: &Ctx, what: &str, total: Duration, attempt: u32) {
    let mut left = total;
    while !left.is_zero() {
        ctx.sink.send(NetEvent::Throttled {
            what: what.to_owned(),
            retry_in_ms: u64::try_from(left.as_millis()).unwrap_or(u64::MAX),
            attempt,
        });
        let step = left.min(Duration::from_secs(1));
        sleep(step).await;
        left -= step;
    }
    // Over: the repeat is on its way. A zero wait takes the countdown away.
    ctx.sink.send(NetEvent::Throttled {
        what: what.to_owned(),
        retry_in_ms: 0,
        attempt,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budgets_follow_the_daemons_deadlines() {
        assert_eq!(Budget::Search.timeout(), Duration::from_secs(25));
        assert_eq!(Budget::Slow.timeout(), Duration::from_secs(60));
        assert_eq!(
            Budget::Git.timeout(),
            DAEMON_GIT_DEADLINE + Duration::from_secs(30),
            "a git mutation gets the daemon's deadline plus 30 s for the answer"
        );
        assert!(Budget::Read.timeout() < Budget::Quick.timeout());
        assert!(Budget::Quick.timeout() < Budget::Search.timeout());
        assert!(Budget::Search.timeout() < Budget::Slow.timeout());
        assert!(Budget::Slow.timeout() < Budget::Git.timeout());
    }

    #[test]
    fn a_refused_replay_settles_the_first_request_only_when_the_daemon_recorded_it() {
        for (status, code) in [
            (400, "bad_request"),
            (404, "not_found"),
            (412, "failed_precondition"),
        ] {
            assert!(settles_the_first(status, Some(code)), "{status}");
            assert!(!settles_the_first(status, None), "{status} from a gateway");
        }
        for (status, code) in [
            (401, "unauthorized"),
            (403, "no_scope"),
            (409, "in_progress"),
            (429, "rate_limited"),
            (500, "internal"),
            (503, "outcome_unknown"),
        ] {
            assert!(!settles_the_first(status, Some(code)), "{status}");
        }
    }

    #[test]
    fn budgets_allow_keys_only_for_keyed_mutation_contract_routes() {
        let o = Budget::Search.options(None);
        assert_eq!(o.timeout, Some(Duration::from_secs(25)));
        assert_eq!(o.idempotency_key, None);
        let path = |cap| api::route_path(cap).unwrap();
        for keyed in ["launch.open", "ci.rerun", "git.sync"] {
            assert!(keyed_route("POST", path(keyed)), "{keyed}");
        }
        assert!(!keyed_route("POST", path("sessions.open")));
        assert!(!keyed_route("GET", path("launch.open")));
    }
}
