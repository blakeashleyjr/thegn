//! Routine-preview `/fire` client with per-task and per-account hourly limits.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thegn_core::secretref::BareAs;

pub const BETA_HEADER: &str = "experimental-cc-routine-2026-04-01";
const WINDOW: Duration = Duration::from_secs(60 * 60);

static REQUESTS: LazyLock<Mutex<RateState>> = LazyLock::new(|| Mutex::new(RateState::default()));

#[derive(Default)]
struct RateState {
    accounts: HashMap<String, VecDeque<Instant>>,
    tasks: HashMap<(String, String), VecDeque<Instant>>,
}

#[derive(Debug, Clone)]
pub struct RoutineOpts<'a> {
    /// API origin, for example `https://api.example`; `/fire` is appended.
    pub api_origin: &'a str,
    /// SecretRef string, resolved at the moment `fire` is called.
    pub token_ref: &'a str,
    /// Stable value-free account identity for rate accounting.
    pub account: &'a str,
    /// Stable task identity for per-task rate accounting.
    pub task_id: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineOutcome {
    pub session_id: String,
    pub url: String,
}

#[derive(Serialize)]
struct FireRequest<'a> {
    task: &'a str,
}

#[derive(Deserialize)]
struct FireResponse {
    ok: bool,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    error: String,
}

/// Fire one routine task. The request token is resolved per call and is never
/// included in errors or tracing fields.
pub async fn fire(
    client: &reqwest::Client,
    task: &str,
    opts: &RoutineOpts<'_>,
) -> Result<RoutineOutcome, String> {
    let token_ref = opts.token_ref.to_string();
    let token = tokio::task::spawn_blocking(move || {
        crate::secret::resolve(&token_ref, BareAs::Literal, "claude-cloud-routine")
    })
    .await
    .map_err(|_| "routine_token_unavailable: secret resolution failed".to_string())?
    .ok_or_else(|| "routine_token_unavailable: configure a resolvable routine token".to_string())?;
    reserve_rate_slot(opts.account, opts.task_id)?;
    let endpoint = format!("{}/fire", opts.api_origin.trim_end_matches('/'));
    let response = client
        .post(endpoint)
        .header("anthropic-beta", BETA_HEADER)
        .bearer_auth(token)
        .json(&FireRequest { task })
        .send()
        .await
        .map_err(|_| "routine_unavailable: could not reach the routine fire endpoint".to_string())?;

    match response.status().as_u16() {
        401 => return Err("routine_not_authorized: check the configured routine token".into()),
        429 => {
            return Err("routine_rate_limited: retry after the provider rate limit resets".into());
        }
        status if !response.status().is_success() => {
            return Err(format!("routine_http_error: endpoint returned HTTP {status}"));
        }
        _ => {}
    }
    let payload: FireResponse = response
        .json()
        .await
        .map_err(|_| "routine_response_invalid: endpoint returned invalid JSON".to_string())?;
    if !payload.ok {
        let mapped = super::errors::map_error(&payload.error);
        return Err(format!("{}: {}", mapped.code, mapped.fix));
    }
    if payload.session_id.trim().is_empty() || payload.url.trim().is_empty() {
        return Err("routine_response_incomplete: response omitted session id or URL".into());
    }
    Ok(RoutineOutcome {
        session_id: payload.session_id,
        url: payload.url,
    })
}

fn reserve_rate_slot(account: &str, task_id: &str) -> Result<(), String> {
    let now = Instant::now();
    let mut state = REQUESTS
        .lock()
        .map_err(|_| "routine_rate_state_unavailable: retry the dispatch".to_string())?;
    admit_rate_slot(&mut state, account, task_id, now)
}

fn admit_rate_slot(
    state: &mut RateState,
    account: &str,
    task_id: &str,
    now: Instant,
) -> Result<(), String> {
    prune(&mut state.accounts, now);
    prune(&mut state.tasks, now);
    let task_key = (account.to_string(), task_id.to_string());
    if state.accounts.get(account).map_or(0, VecDeque::len) >= 100
        || state.tasks.get(&task_key).map_or(0, VecDeque::len) >= 30
    {
        return Err(
            "routine_rate_limited: retry after the hourly task or account limit resets".into(),
        );
    }
    state.accounts.entry(account.to_string()).or_default().push_back(now);
    state.tasks.entry(task_key).or_default().push_back(now);
    Ok(())
}

fn prune<K: std::hash::Hash + Eq>(entries: &mut HashMap<K, VecDeque<Instant>>, now: Instant) {
    entries.retain(|_, stamps| {
        while stamps
            .front()
            .is_some_and(|stamp| now.duration_since(*stamp) >= WINDOW)
        {
            if stamps.pop_front().is_none() {
                break;
            }
        }
        !stamps.is_empty()
    });
}

#[cfg(test)]
mod tests {
    use super::{RateState, admit_rate_slot, prune};
    use std::collections::{HashMap, VecDeque};
    use std::time::{Duration, Instant};

    #[test]
    fn expired_rate_entries_are_removed() {
        let now = Instant::now();
        let mut entries = HashMap::from([(
            "task",
            VecDeque::from([now - Duration::from_secs(3601)]),
        )]);
        prune(&mut entries, now);
        assert!(entries.is_empty());
    }

    #[test]
    fn routine_limits_are_30_per_task_and_100_per_account_per_hour() {
        let now = Instant::now();
        let mut task_limited = RateState::default();
        for _ in 0..30 {
            assert!(admit_rate_slot(&mut task_limited, "acct-a", "task-a", now).is_ok());
        }
        assert!(admit_rate_slot(&mut task_limited, "acct-a", "task-a", now).is_err());

        let mut account_limited = RateState::default();
        for task in 0..100 {
            assert!(admit_rate_slot(
                &mut account_limited,
                "acct-b",
                &task.to_string(),
                now
            )
            .is_ok());
        }
        assert!(admit_rate_slot(&mut account_limited, "acct-b", "task-over", now).is_err());
    }
}
