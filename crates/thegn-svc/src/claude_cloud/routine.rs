//! Routine-preview `/fire` client with per-routine and per-account hourly limits.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thegn_core::secretref::SecretRef;

pub const BETA_HEADER: &str = "experimental-cc-routine-2026-04-01";
const API_VERSION: &str = "2023-06-01";
const WINDOW: Duration = Duration::from_secs(60 * 60);
/// Upper bound on any routine fire response body (success or error envelope).
const RESPONSE_BODY_LIMIT: usize = 1024 * 1024;

/// Network bounds for one routine fire. Tests shrink these; production uses `DEFAULT`.
#[derive(Debug, Clone, Copy)]
struct FireLimits {
    connect_timeout: Duration,
    timeout: Duration,
    body_limit: usize,
}

impl FireLimits {
    const DEFAULT: Self = Self {
        connect_timeout: Duration::from_secs(10),
        timeout: Duration::from_secs(60),
        body_limit: RESPONSE_BODY_LIMIT,
    };
}

static REQUESTS: LazyLock<Mutex<RateState>> = LazyLock::new(|| Mutex::new(RateState::default()));

#[derive(Default)]
struct RateState {
    accounts: HashMap<String, VecDeque<Instant>>,
    routines: HashMap<String, VecDeque<Instant>>,
}

#[derive(Clone)]
pub struct RoutineOpts<'a> {
    /// Full trigger URL shown by Claude Code when the API trigger is created.
    pub trigger_url: &'a str,
    /// Typed secret reference, resolved at the moment `fire` is called.
    pub token_ref: SecretRef,
    /// Stable value-free account identity for rate accounting.
    pub account: &'a str,
}

impl std::fmt::Debug for RoutineOpts<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutineOpts")
            .field("trigger_url", &self.trigger_url)
            .field("token_ref", &self.token_ref)
            .field("account", &self.account)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineOutcome {
    pub session_id: String,
    pub url: String,
}

#[derive(Serialize)]
struct FireRequest<'a> {
    text: &'a str,
}

#[derive(Deserialize)]
struct FireResponse {
    #[serde(default)]
    claude_code_session_id: String,
    #[serde(default)]
    claude_code_session_url: String,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: Option<ProviderError>,
}

#[derive(Deserialize)]
struct ProviderError {
    message: String,
}

/// Fire one routine task. The credential is resolved per call and never included in errors.
pub async fn fire(task: &str, opts: &RoutineOpts<'_>) -> Result<RoutineOutcome, String> {
    let endpoint = validate_trigger_url(opts.trigger_url, false)?;
    fire_at(task, opts, endpoint, FireLimits::DEFAULT).await
}

async fn fire_at(
    task: &str,
    opts: &RoutineOpts<'_>,
    endpoint: reqwest::Url,
    limits: FireLimits,
) -> Result<RoutineOutcome, String> {
    let reference = opts.token_ref.clone();
    let token = tokio::task::spawn_blocking(move || {
        crate::secret::resolve_ref(&reference, "claude-cloud-routine")
    })
    .await
    .map_err(|_| "routine_token_unavailable: secret resolution failed".to_string())?
    .ok_or_else(|| "routine_token_unavailable: configure a resolvable routine token".to_string())?;
    let routine_id = endpoint
        .path()
        .strip_prefix("/v1/claude_code/routines/")
        .and_then(|path| path.strip_suffix("/fire"))
        .ok_or_else(|| {
            "routine_endpoint_invalid: trigger URL omitted the routine identity".to_string()
        })?;
    reserve_rate_slot(opts.account, routine_id)?;
    let client = crate::reqwest_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(limits.connect_timeout)
        .timeout(limits.timeout)
        .build()
        .map_err(|_| "routine_unavailable: could not create the routine client".to_string())?;
    let response = client
        .post(endpoint)
        .header("anthropic-beta", BETA_HEADER)
        .header("anthropic-version", API_VERSION)
        .bearer_auth(token)
        .json(&FireRequest { text: task })
        .send()
        .await
        .map_err(|_| {
            "routine_unavailable: could not reach the routine fire endpoint".to_string()
        })?;

    let status = response.status();
    if status.as_u16() == 401 {
        return Err("routine_not_authorized: check the configured routine token".into());
    }
    if status.as_u16() == 429 {
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        return Err(match retry_after {
            Some(value) => format!("routine_rate_limited: retry after {value}"),
            None => "routine_rate_limited: retry after the provider rate limit resets".into(),
        });
    }
    if !status.is_success() {
        let message =
            crate::provider::response_bytes(response, "routine", "fire", limits.body_limit)
                .await
                .ok()
                .and_then(|bytes| serde_json::from_slice::<ErrorEnvelope>(&bytes).ok())
                .and_then(|envelope| envelope.error.map(|error| error.message))
                .unwrap_or_default();
        let mapped = super::errors::map_error(&message);
        return Err(format!(
            "routine_http_error: HTTP {}: {}",
            status.as_u16(),
            mapped.fix
        ));
    }
    let bytes = crate::provider::response_bytes(response, "routine", "fire", limits.body_limit)
        .await
        .map_err(|_| {
            "routine_response_invalid: endpoint response was too large or could not be read"
                .to_string()
        })?;
    let payload: FireResponse = serde_json::from_slice(&bytes)
        .map_err(|_| "routine_response_invalid: endpoint returned invalid JSON".to_string())?;
    if payload.claude_code_session_id.trim().is_empty()
        || payload.claude_code_session_url.trim().is_empty()
    {
        return Err("routine_response_incomplete: response omitted session id or URL".into());
    }
    Ok(RoutineOutcome {
        session_id: payload.claude_code_session_id,
        url: payload.claude_code_session_url,
    })
}

fn validate_trigger_url(raw: &str, allow_loopback_http: bool) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw)
        .map_err(|_| "routine_endpoint_invalid: configure a valid HTTPS trigger URL".to_string())?;
    let loopback = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]"
    });
    let provider_host = url
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("api.anthropic.com"));
    let https_provider = provider_host && url.scheme() == "https";
    let loopback_http = allow_loopback_http && url.scheme() == "http" && loopback;
    if !https_provider && !loopback_http {
        return Err("routine_endpoint_invalid: trigger URL must use HTTPS".into());
    }
    if url.username() != "" || url.password().is_some() || url.fragment().is_some() {
        return Err("routine_endpoint_invalid: trigger URL contains disallowed components".into());
    }
    let trigger_id = url
        .path()
        .strip_prefix("/v1/claude_code/routines/")
        .and_then(|path| path.strip_suffix("/fire"));
    if trigger_id.is_none_or(|id| id.is_empty() || id.contains('/')) {
        return Err(
            "routine_endpoint_invalid: use the full Claude Code routine trigger URL".into(),
        );
    }
    Ok(url)
}

fn reserve_rate_slot(account: &str, routine_id: &str) -> Result<(), String> {
    let mut state = REQUESTS
        .lock()
        .map_err(|_| "routine_rate_state_unavailable: retry the dispatch".to_string())?;
    let now = Instant::now();
    admit_rate_slot(&mut state, account, routine_id, now)
}

fn admit_rate_slot(
    state: &mut RateState,
    account: &str,
    routine_id: &str,
    now: Instant,
) -> Result<(), String> {
    prune(&mut state.accounts, now);
    prune(&mut state.routines, now);
    let routine_key = routine_id.to_string();
    if state.accounts.get(account).map_or(0, VecDeque::len) >= 100
        || state.routines.get(&routine_key).map_or(0, VecDeque::len) >= 30
    {
        return Err(
            "routine_rate_limited: retry after the hourly routine or account limit resets".into(),
        );
    }
    state
        .accounts
        .entry(account.to_string())
        .or_default()
        .push_back(now);
    state
        .routines
        .entry(routine_key)
        .or_default()
        .push_back(now);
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
    use super::{
        FireLimits, RateState, RoutineOpts, admit_rate_slot, fire_at, prune, validate_trigger_url,
    };
    use std::collections::{HashMap, VecDeque};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use thegn_core::secretref::{BareAs, SecretRef};

    #[test]
    fn trigger_url_requires_https_and_full_identifier() {
        assert!(
            validate_trigger_url(
                "http://example.test/v1/claude_code/routines/trig_a/fire",
                false
            )
            .is_err()
        );
        assert!(
            validate_trigger_url(
                "https://example.test/v1/claude_code/routines/trig_a/fire",
                false
            )
            .is_err()
        );
        assert!(validate_trigger_url("https://api.anthropic.com/fire", false).is_err());
        assert!(
            validate_trigger_url(
                "https://api.anthropic.com/v1/claude_code/routines/trig_a/fire",
                false
            )
            .is_ok()
        );
        assert!(
            validate_trigger_url(
                "http://127.0.0.1:8080/v1/claude_code/routines/trig_a/fire",
                true
            )
            .is_ok()
        );
    }

    #[test]
    fn routine_options_debug_redacts_literal_token() {
        let opts = super::RoutineOpts {
            trigger_url: "https://api.anthropic.com/v1/claude_code/routines/trig_a/fire",
            token_ref: SecretRef::parse("sentinel-secret-value", BareAs::Literal),
            account: "account-a",
        };
        assert!(!format!("{opts:?}").contains("sentinel-secret-value"));
    }

    #[tokio::test]
    async fn fire_uses_full_wire_contract_and_resolves_changed_token_per_call() {
        for token in ["first-token", "second-token"] {
            let (endpoint, server) = serve_once(
                "200 OK",
                r#"{"type":"routine_fire","claude_code_session_id":"session_test","claude_code_session_url":"https://claude.ai/code/session_test"}"#,
                None,
            );
            let opts = RoutineOpts {
                trigger_url: "https://api.anthropic.com/v1/claude_code/routines/trig_placeholder/fire",
                token_ref: SecretRef::parse(token, BareAs::Literal),
                account: "routine-wire-test",
            };
            let outcome = fire_at(
                "rendered task",
                &opts,
                reqwest::Url::parse(&endpoint).unwrap(),
                FireLimits::DEFAULT,
            )
            .await
            .unwrap();
            assert_eq!(outcome.session_id, "session_test");
            let request = server.join().unwrap();
            let lower = request.to_ascii_lowercase();
            assert!(request.starts_with("POST /v1/claude_code/routines/trig_test/fire "));
            assert!(lower.contains("anthropic-version: 2023-06-01"));
            assert!(lower.contains("anthropic-beta: experimental-cc-routine-2026-04-01"));
            assert!(lower.contains(&format!("authorization: bearer {token}")));
            assert!(request.contains(r#"{"text":"rendered task"}"#));
        }
    }

    #[tokio::test]
    async fn fire_maps_auth_and_rate_limit_and_validates_before_secret_resolution() {
        let opts = RoutineOpts {
            trigger_url: "http://example.test/v1/claude_code/routines/trig_bad/fire",
            token_ref: SecretRef::parse("not-a-token", BareAs::Literal),
            account: "routine-invalid-test",
        };
        assert!(
            super::fire("task", &opts)
                .await
                .unwrap_err()
                .starts_with("routine_endpoint_invalid:")
        );

        let (endpoint, server) = serve_once("401 Unauthorized", "{}", None);
        let auth_opts = RoutineOpts {
            trigger_url: "https://api.anthropic.com/v1/claude_code/routines/trig_auth/fire",
            ..opts.clone()
        };
        assert!(
            fire_at(
                "task",
                &auth_opts,
                reqwest::Url::parse(&endpoint).unwrap(),
                FireLimits::DEFAULT,
            )
            .await
            .unwrap_err()
            .starts_with("routine_not_authorized:")
        );
        assert!(server.join().unwrap().starts_with("POST "));

        let (endpoint, server) = serve_once("429 Too Many Requests", "{}", Some("42"));
        let rate_opts = RoutineOpts { ..opts };
        assert!(
            fire_at(
                "task",
                &rate_opts,
                reqwest::Url::parse(&endpoint).unwrap(),
                FireLimits::DEFAULT,
            )
            .await
            .unwrap_err()
            .contains("retry after 42")
        );
        assert!(server.join().unwrap().starts_with("POST "));
    }

    #[tokio::test]
    async fn fire_times_out_against_a_listener_that_never_responds() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!(
            "http://{}/v1/claude_code/routines/trig_timeout/fire",
            listener.local_addr().unwrap()
        );
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream);
            std::thread::sleep(Duration::from_secs(3));
        });
        let opts = RoutineOpts {
            trigger_url: "https://api.anthropic.com/v1/claude_code/routines/trig_timeout/fire",
            token_ref: SecretRef::parse("timeout-token", BareAs::Literal),
            account: "routine-timeout-test",
        };
        let limits = FireLimits {
            connect_timeout: Duration::from_millis(500),
            timeout: Duration::from_millis(300),
            body_limit: 1024,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            fire_at(
                "task",
                &opts,
                reqwest::Url::parse(&endpoint).unwrap(),
                limits,
            ),
        )
        .await
        .expect("fire_at must honour its own timeout");
        assert!(result.unwrap_err().starts_with("routine_unavailable:"));
    }

    #[tokio::test]
    async fn fire_refuses_a_streamed_body_over_the_cap() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!(
            "http://{}/v1/claude_code/routines/trig_streamed/fire",
            listener.local_addr().unwrap()
        );
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream);
            let header =
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n";
            stream.write_all(header).unwrap_or(());
            stream.write_all(&[b'a'; 4096]).unwrap_or(());
        });
        let opts = RoutineOpts {
            trigger_url: "https://api.anthropic.com/v1/claude_code/routines/trig_streamed/fire",
            token_ref: SecretRef::parse("streamed-token", BareAs::Literal),
            account: "routine-streamed-test",
        };
        let limits = FireLimits {
            connect_timeout: Duration::from_millis(500),
            timeout: Duration::from_secs(2),
            body_limit: 1024,
        };
        let result = fire_at(
            "task",
            &opts,
            reqwest::Url::parse(&endpoint).unwrap(),
            limits,
        )
        .await;
        assert!(result.unwrap_err().starts_with("routine_response_invalid:"));
    }

    #[tokio::test]
    async fn fire_refuses_a_declared_content_length_over_the_cap() {
        let body = Box::leak("x".repeat(2048).into_boxed_str());
        let (endpoint, _server) = serve_once("200 OK", body, None);
        let opts = RoutineOpts {
            trigger_url: "https://api.anthropic.com/v1/claude_code/routines/trig_declared/fire",
            token_ref: SecretRef::parse("declared-token", BareAs::Literal),
            account: "routine-declared-test",
        };
        let limits = FireLimits {
            connect_timeout: Duration::from_millis(500),
            timeout: Duration::from_secs(2),
            body_limit: 1024,
        };
        let result = fire_at(
            "task",
            &opts,
            reqwest::Url::parse(&endpoint).unwrap(),
            limits,
        )
        .await;
        assert!(result.unwrap_err().starts_with("routine_response_invalid:"));
    }

    fn read_request(stream: &mut std::net::TcpStream) -> String {
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let count = stream.read(&mut buffer).unwrap();
            request.extend_from_slice(&buffer[..count]);
            let text = String::from_utf8_lossy(&request);
            if let Some((headers, body_part)) = text.split_once("\r\n\r\n") {
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|value| value.parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if body_part.len() >= length {
                    break;
                }
            }
        }
        String::from_utf8(request).unwrap()
    }

    fn serve_once(
        status: &'static str,
        body: &'static str,
        retry_after: Option<&'static str>,
    ) -> (String, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!(
            "http://{}/v1/claude_code/routines/trig_test/fire",
            listener.local_addr().unwrap()
        );
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            let retry =
                retry_after.map_or(String::new(), |value| format!("Retry-After: {value}\r\n"));
            write!(
                stream,
                "HTTP/1.1 {status}\r\n{retry}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            request
        });
        (endpoint, server)
    }

    #[test]
    fn expired_reservation_is_pruned_after_a_later_competing_reservation() {
        let now = Instant::now();
        let mut entries = HashMap::from([(
            "routine",
            VecDeque::from([
                now - Duration::from_secs(3601),
                now - Duration::from_secs(1),
            ]),
        )]);
        prune(&mut entries, now);
        assert_eq!(entries.get("routine").map(VecDeque::len), Some(1));
    }

    #[test]
    fn routine_limits_are_30_per_routine_and_100_per_account_per_hour() {
        let now = Instant::now();
        let mut routine_limited = RateState::default();
        for _ in 0..30 {
            assert!(admit_rate_slot(&mut routine_limited, "acct-a", "trig-a", now).is_ok());
        }
        assert!(admit_rate_slot(&mut routine_limited, "acct-a", "trig-a", now).is_err());

        let mut account_limited = RateState::default();
        for routine in 0..100 {
            assert!(
                admit_rate_slot(
                    &mut account_limited,
                    "acct-b",
                    &format!("trig-{routine}"),
                    now
                )
                .is_ok()
            );
        }
        assert!(admit_rate_slot(&mut account_limited, "acct-b", "trig-over", now).is_err());
    }
}
