//! `thegn api` — the capability catalog as a generic client.
//!
//! - `list` — every catalog row: id, required scope, surfaces, summary. What
//!   you see is what every door (HTTP, CLI, MCP, plugin `host.call`)
//!   projects, because they all read `thegn_core::capability::CATALOG`.
//! - `schema` — the committed control wire schema (`docs/api/control-v1.json`,
//!   pinned by `thegn-svc`'s snapshot test): types + `(cap, method, path)`
//!   routes.
//! - `call <cap> [--params '<json>'] [--idempotency-key <key>] [--json]` — resolve the capability's
//!   HTTP route from the `API_CALLS` table and perform it over the control
//!   socket. The raw capability value is printed by default; `--json` wraps it
//!   with the verified daemon identity. No per-verb client code: a newly routed
//!   verb is callable the moment its route lands (the route-coverage tests
//!   force that moment).
//!
//! `{placeholders}` in the path template are filled from params (and removed
//! from the body); remaining params ride the query string on `GET`/`DELETE`,
//! declared query params ride it on every method, and other params ride the
//! JSON body on `POST`. Streaming caps (`WS`) are not callable here —
//! use `thegn attach` / the events endpoints.

use anyhow::{Context, Result};
use clap::Subcommand;
use thegn_core::config::Config;
use thegn_core::outln;
use thegn_svc::control::routes::api_call_for;

/// The machine-readable coverage document is a local diagnostic contract,
/// separate from the control wire schema. Increment it when its JSON shape
/// changes incompatibly; additive keys do not bump it.
pub(crate) const COVERAGE_SCHEMA_VERSION: u32 = 2;

/// The committed wire schema — embedded so `schema` needs no checkout.
const CONTROL_SCHEMA: &str = include_str!("../../../../docs/api/control-v1.json");

#[derive(Subcommand, Clone)]
pub enum Action {
    /// List the capability catalog (id, scope, surfaces, summary).
    List {
        /// Emit machine-readable JSON instead of the text table.
        #[arg(long)]
        json: bool,
    },
    /// Per-surface coverage ledger (implemented / stub / excused / declared).
    Coverage {
        /// Emit machine-readable JSON instead of the text table.
        #[arg(long)]
        json: bool,
    },
    /// Print the control wire schema (docs/api/control-v1.json).
    Schema,
    /// Call a capability by catalog id over the control socket.
    Call {
        /// The capability id, e.g. `worktrees.list`, `notify.push`.
        cap: String,
        /// JSON object of parameters (path placeholders + body/query).
        #[arg(long)]
        params: Option<String>,
        /// Send this key so the call can be retried without running twice. If
        /// the outcome is unknown (timeout, lost connection), repeat the exact
        /// call with the same key; use a new key for a new operation. 22 to 32
        /// characters from A-Z, a-z, 0-9, `_` and `-` (16 to 64 for
        /// `sessions.input`). Refused for a capability that is not keyed.
        #[arg(long, value_name = "KEY", allow_hyphen_values = true)]
        idempotency_key: Option<String>,
        /// Include the daemon instance alongside the result.
        #[arg(long)]
        json: bool,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::List { json } => list(json),
        Action::Coverage { json } => coverage(json),
        Action::Schema => print_schema(),
        Action::Call {
            cap,
            params,
            idempotency_key,
            json,
        } => call(
            cfg,
            &cap,
            params.as_deref(),
            idempotency_key.as_deref(),
            json,
        ),
    }
}

/// Print only the embedded schema; no configuration or controller is needed.
pub(crate) fn print_schema() -> Result<()> {
    outln!("{}", CONTROL_SCHEMA.trim_end());
    Ok(())
}

/// Every surface's implemented capability-id table, gathered from the
/// authoritative source each door projects — the same tables the per-surface
/// coverage tests assert. Local introspection; no daemon needed.
pub(crate) fn surface_ledgers() -> Vec<thegn_core::capability::SurfaceLedger> {
    use thegn_core::capability::{Surface, ledger};
    let plugin = thegn_core::plugin_api::plugin_host_call_caps();
    // The plugin event feed is a stream, delivered by the resident-plugin
    // subscribe bridge rather than host.call — implemented, just not a call.
    let mut plugin_impl = plugin.clone();
    if thegn_core::capability::lookup("events.subscribe")
        .is_some_and(|c| c.surfaces().contains(Surface::Plugin))
    {
        plugin_impl.push("events.subscribe");
    }
    vec![
        ledger(
            Surface::Http,
            &thegn_svc::control::routes::implemented_caps(),
        ),
        ledger(Surface::Cli, &super::session::cli_control_caps()),
        ledger(Surface::Mcp, thegn_core::mcp::state::MCP_STATE_CAPS),
        ledger(Surface::Plugin, &plugin_impl),
    ]
}

/// One generated coverage snapshot shared by the API and doctor reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoverageReport {
    pub(crate) revision: String,
    pub(crate) schema_version: u32,
    pub(crate) surfaces: Vec<thegn_core::capability::SurfaceLedger>,
}

pub(crate) fn coverage_report() -> CoverageReport {
    CoverageReport {
        revision: crate::diag::build_string().unwrap_or_else(|| "unavailable".to_string()),
        schema_version: COVERAGE_SCHEMA_VERSION,
        surfaces: surface_ledgers(),
    }
}

fn surface_json(ledger: &thegn_core::capability::SurfaceLedger) -> serde_json::Value {
    let mut excused_by_disposition = std::collections::BTreeMap::<&str, usize>::new();
    let gaps = ledger
        .gaps
        .iter()
        .map(|(id, why)| {
            let disposition = thegn_core::capability::gap_disposition(id, ledger.surface);
            let code = disposition.map_or("unclassified", |value| value.code());
            let review = disposition.and_then(|value| value.review());
            *excused_by_disposition.entry(code).or_default() += 1;
            serde_json::json!({
                "capability": id,
                "reason": why,
                "disposition": code,
                "review": review,
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "surface": ledger.surface.as_str(),
        "implemented": ledger.implemented,
        "stub": ledger.stub,
        "excused": ledger.excused,
        "declared": ledger.declared,
        "gaps": gaps,
        "excused_by_disposition": excused_by_disposition,
    })
}

/// Every catalog row that does not reach every surface, with why: the
/// declared narrowing (`restricted_because`) and/or the plugin exclusion.
/// Every row listed carries at least one reason (THE-3965).
fn restricted_json() -> Vec<serde_json::Value> {
    use thegn_core::capability::{CATALOG, SurfaceSet};
    CATALOG
        .iter()
        .filter(|c| c.surfaces() != SurfaceSet::ALL)
        .map(|c| {
            serde_json::json!({
                "capability": c.id.as_str(),
                "surfaces": c.surfaces().names(),
                "restricted_because": c.restricted_because,
                "plugin_excluded_because": c.plugin_exclusion(),
            })
        })
        .collect()
}

fn ratchet_count(contents: &str) -> usize {
    contents
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .collect::<std::collections::HashSet<_>>()
        .len()
}

fn dogfooding_ratchet_counts() -> serde_json::Value {
    serde_json::json!({
        "api-bypass": ratchet_count(include_str!("../../../../test/api-bypass-ratchet.txt")),
        "frontend-db": ratchet_count(include_str!("../../../../test/frontend-db-ratchet.txt")),
        "frontend-git": ratchet_count(include_str!("../../../../test/frontend-git-ratchet.txt")),
        "cli-direct-connect": ratchet_count(include_str!(
            "../../../../test/cli-direct-connect-ratchet.txt"
        )),
        "gui-direct-io": ratchet_count(include_str!("../../../../test/gui-direct-io-ratchet.txt")),
        "gui-route-literal": ratchet_count(include_str!(
            "../../../../test/gui-route-literal-ratchet.txt"
        )),
    })
}

pub(crate) fn coverage_json(report: &CoverageReport) -> serde_json::Value {
    serde_json::json!({
        "revision": &report.revision,
        "schema_version": report.schema_version,
        "surfaces": report.surfaces.iter().map(surface_json).collect::<Vec<_>>(),
        "restricted": restricted_json(),
        "dogfooding_ratchets": dogfooding_ratchet_counts(),
    })
}

/// Render the human document from the same snapshot used by `coverage_json`.
pub(crate) fn coverage_text(report: &CoverageReport) -> String {
    use std::fmt::Write as _;

    let mut text = String::new();
    writeln!(text, "revision: {}", report.revision).expect("writing a String cannot fail");
    writeln!(text, "schema_version: {}", report.schema_version)
        .expect("writing a String cannot fail");
    writeln!(
        text,
        "{:<8} {:>11} {:>4} {:>7} {:>8}",
        "surface", "implemented", "stub", "excused", "declared"
    )
    .expect("writing a String cannot fail");
    for ledger in &report.surfaces {
        writeln!(
            text,
            "{:<8} {:>11} {:>4} {:>7} {:>8}",
            ledger.surface.as_str(),
            ledger.implemented,
            ledger.stub,
            ledger.excused,
            ledger.declared,
        )
        .expect("writing a String cannot fail");
    }
    let mut any = false;
    for ledger in &report.surfaces {
        for (id, why) in &ledger.gaps {
            if !any {
                text.push_str("\nexcused gaps (disposition, review):\n");
                any = true;
            }
            let disposition = thegn_core::capability::gap_disposition(id, ledger.surface);
            let code = disposition.map_or("unclassified", |value| value.code());
            let review = disposition.and_then(|value| value.review()).unwrap_or("-");
            writeln!(
                text,
                "  {:<8} {:<18} {:<10} {:<8} {}",
                ledger.surface.as_str(),
                id,
                code,
                review,
                why
            )
            .expect("writing a String cannot fail");
        }
    }
    if !any {
        text.push_str("\nno excused gaps — the catalog is fully covered\n");
    }
    text.push_str("\nrestricted rows (surfaces, reason):\n");
    for c in thegn_core::capability::CATALOG
        .iter()
        .filter(|c| c.surfaces() != thegn_core::capability::SurfaceSet::ALL)
    {
        let mut why: Vec<String> = c
            .restricted_because
            .map(str::to_string)
            .into_iter()
            .collect();
        if let Some(plugin) = c.plugin_exclusion() {
            why.push(format!("plugin: {plugin}"));
        }
        writeln!(
            text,
            "  {:<26} {:<20} {}",
            c.id.as_str(),
            c.surfaces().names().join(","),
            why.join("; ")
        )
        .expect("writing a String cannot fail");
    }
    text
}

/// The per-surface coverage ledger — what `thegn api coverage` prints.
pub(crate) fn coverage(json: bool) -> Result<()> {
    let report = coverage_report();
    if json {
        return super::emit_json(&coverage_json(&report));
    }
    outln!("{}", coverage_text(&report).trim_end());
    Ok(())
}

/// The `callable` route shape for `api list --json`: streaming (`WS`) rows are
/// routes but not callable through `thegn api call`.
fn callable_route_json(cap: &str) -> Option<serde_json::Value> {
    api_call_for(cap)
        .filter(|(method, _)| *method != "WS")
        .map(|(method, path)| serde_json::json!({"method": method, "path": path}))
}

pub(crate) fn list(json: bool) -> Result<()> {
    use thegn_core::capability::{CATALOG, Surface, scope_of};
    if json {
        let rows: Vec<serde_json::Value> = CATALOG
            .iter()
            .map(|c| {
                let surfaces: Vec<&str> = Surface::ALL
                    .iter()
                    .filter(|s| c.surfaces().contains(**s))
                    .map(|s| s.as_str())
                    .collect();
                serde_json::json!({
                    "id": c.id.as_str(),
                    "scope": format!("{:?}", scope_of(c)).to_lowercase(),
                    "surfaces": surfaces,
                    "summary": c.summary,
                    "since": c.since,
                    "deprecated": c.deprecated,
                    "stub": c.stub,
                    "callable": callable_route_json(c.id.as_str()),
                })
            })
            .collect();
        return super::emit_json(&rows);
    }
    for c in CATALOG {
        let surfaces: Vec<&str> = Surface::ALL
            .iter()
            .filter(|s| c.surfaces().contains(**s))
            .map(|s| s.as_str())
            .collect();
        // Mark routed-but-inert stubs so a reader never mistakes one for a
        // working capability.
        let summary = match c.stub {
            Some(_) => format!("[stub] {}", c.summary),
            None => c.summary.to_string(),
        };
        outln!(
            "{:<20} {:<6} {:<28} {}",
            c.id.as_str(),
            format!("{:?}", scope_of(c)).to_lowercase(),
            surfaces.join(","),
            summary
        );
    }
    Ok(())
}

/// Resolve a generic capability call into `(method, path_with_query, body)`
/// over the control socket, from the shared route table. Path placeholders are
/// filled from `params` (and removed from the body); on `GET`/`DELETE` the
/// remaining params ride the query string, otherwise the JSON body.
///
/// A thin adapter over [`thegn_svc::control::routes::build_call`] — the ONE
/// catalog-id → route spine (also used by `thegn api call` and the push command
/// inbox) — so the plugin `host.call` dispatcher reaches a newly routed verb
/// with no per-verb code and cannot drift from the other doors.
pub(crate) fn resolve_call(
    cap: &str,
    params: serde_json::Value,
) -> Result<(&'static str, String, Option<serde_json::Value>)> {
    let params: serde_json::Map<String, serde_json::Value> = match params {
        serde_json::Value::Null => Default::default(),
        serde_json::Value::Object(m) => m,
        _ => anyhow::bail!("params must be a JSON object"),
    };
    thegn_svc::control::routes::build_call(cap, params).map_err(|e| anyhow::anyhow!(e))
}

/// Host-owned capabilities cannot be driven from inside a sandbox through the
/// generic door either: the sandbox-profile pin set shares the CLI's refusal.
fn guard_host_owned(cap: &str, inside_sandbox: bool) -> Result<()> {
    if cap == "worktrees.sandbox_profile_set" {
        thegn_core::sandbox_pin::refuse_inside_sandbox(inside_sandbox)?;
    }
    Ok(())
}

fn call_reply(instance: Option<serde_json::Value>, result: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "instance": instance,
        "result": result,
    })
}

fn format_call_output(
    instance: Option<serde_json::Value>,
    result: serde_json::Value,
    json: bool,
) -> serde_json::Value {
    if json {
        call_reply(instance, result)
    } else {
        result
    }
}

async fn perform_call(
    client: &thegn_svc::control::client::ControlClient,
    cap: &str,
    params: Option<&str>,
    idempotency_key: Option<&str>,
) -> Result<serde_json::Value> {
    let params: serde_json::Map<String, serde_json::Value> = match params {
        None => Default::default(),
        Some(p) => serde_json::from_str::<serde_json::Value>(p)
            .context("--params must be a JSON object")?
            .as_object()
            .cloned()
            .context("--params must be a JSON object")?,
    };
    // The catalog id → (method, path, body) mapping is shared with the push
    // command inbox — one dispatch spine, never two.
    let (method, path, body) =
        thegn_svc::control::routes::build_call(cap, params).map_err(|e| anyhow::anyhow!(e))?;
    client
        .call_raw_keyed(method, &path, body, idempotency_key)
        .await
}

async fn call_output(
    cfg: &Config,
    cap: &str,
    params: Option<&str>,
    idempotency_key: Option<&str>,
    json: bool,
) -> Result<serde_json::Value> {
    guard_host_owned(cap, std::env::var_os("THEGN_SANDBOX").is_some())?;
    // Before connecting: the daemon ignores a key on an unkeyed capability, so
    // sending it would promise a safe retry that does not exist.
    if let Some(key) = idempotency_key {
        thegn_svc::control::routes::check_idempotency_key(cap, key)
            .map_err(|e| anyhow::anyhow!(e))?;
    }
    let (client, instance) = super::session::connect_with_identity(cfg).await?;
    let out = perform_call(&client, cap, params, idempotency_key).await?;
    Ok(format_call_output(instance, out, json))
}

fn call(
    cfg: &Config,
    cap: &str,
    params: Option<&str>,
    idempotency_key: Option<&str>,
    json: bool,
) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let output = rt.block_on(call_output(cfg, cap, params, idempotency_key, json))?;
    super::emit_json(&output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_owned_pin_set_is_refused_inside_a_sandbox() {
        let error = guard_host_owned("worktrees.sandbox_profile_set", true)
            .unwrap_err()
            .to_string();
        assert_eq!(error, thegn_core::sandbox_pin::HOST_OWNED_REFUSAL);
        assert!(guard_host_owned("worktrees.sandbox_profile_set", false).is_ok());
        assert!(guard_host_owned("worktrees.sandbox_profile", true).is_ok());
    }

    #[test]
    fn api_list_marks_streaming_routes_uncallable() {
        assert!(callable_route_json("events.subscribe").is_none());
        assert_eq!(
            callable_route_json("sessions.list"),
            Some(serde_json::json!({
                "method": "GET",
                "path": "/v1/sessions",
            }))
        );
    }

    #[test]
    fn every_routed_cap_is_callable_or_streaming() {
        // The catalog + route tables agree: `call` can resolve every cap the
        // HTTP surface implements (WS rows excepted by the streaming error).
        for c in thegn_core::capability::CATALOG {
            if let Some((method, path)) = api_call_for(c.id.as_str()) {
                assert!(path.starts_with("/v1/"), "{}", c.id.as_str());
                assert!(matches!(method, "GET" | "POST" | "DELETE" | "WS"));
            }
        }
    }

    #[test]
    fn api_call_json_reply_identifies_the_daemon_instance() {
        let reply = call_reply(
            Some(serde_json::json!({
                "channel": "dev",
                "state_scope": "v1-example-scope",
            })),
            serde_json::json!([{"id": "session-1"}]),
        );
        assert_eq!(reply["instance"]["channel"], "dev");
        assert_eq!(reply["instance"]["state_scope"], "v1-example-scope");
        assert_eq!(reply["result"][0]["id"], "session-1");
    }

    #[test]
    fn api_call_raw_reply_preserves_the_capability_shape() {
        let result = serde_json::json!([{"id": "session-1"}]);
        assert_eq!(format_call_output(None, result.clone(), false), result);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn api_call_validates_scope_channel_and_uses_the_same_server_identity() {
        use axum::{Json, Router, routing::get};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        async fn serve_scope_and_sessions(
            socket: std::path::PathBuf,
            scope: String,
            channel: String,
            second_channel: String,
            scope_requests: Arc<AtomicUsize>,
            session_requests: Arc<AtomicUsize>,
        ) -> tokio::task::JoinHandle<()> {
            let app = Router::new()
                .route(
                    "/health",
                    get(|| async { Json(serde_json::json!({ "ok": true })) }),
                )
                .route(
                    "/daemon/scope",
                    get(move || {
                        let scope = scope.clone();
                        let channel = channel.clone();
                        let second_channel = second_channel.clone();
                        let requests = scope_requests.clone();
                        async move {
                            let attempt = requests.fetch_add(1, Ordering::SeqCst);
                            let (scope, channel) = if attempt == 0 {
                                (scope, channel)
                            } else {
                                ("v1-unvalidated-second-probe".to_owned(), second_channel)
                            };
                            Json(serde_json::json!({ "scope": scope, "channel": channel }))
                        }
                    }),
                )
                .route(
                    "/v1/sessions",
                    get(move || {
                        let requests = session_requests.clone();
                        async move {
                            requests.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!([{ "id": "server-session" }]))
                        }
                    }),
                );
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            tokio::spawn(async move {
                axum::serve(
                    thegn_svc::ipc::IpcListener::Unix(listener),
                    app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
                )
                .await
                .unwrap();
            })
        }

        let temp = tempfile::tempdir().unwrap();
        let _state = crate::testenv::IsolatedState::with_env_unset(
            &[],
            &["THEGN_CONTROL_ADDR", "THEGN_CONTROL_TOKEN", "THEGN_SANDBOX"],
        );
        let scope = crate::daemon::scope_aliases()[0].clone();
        let expected_channel = crate::channel_state::current().as_str();
        let other_channel = if expected_channel == "dev" {
            "stable"
        } else {
            "dev"
        };
        let scope_requests = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let mismatch_socket = temp.path().join("mismatch.sock");
        let mismatch_server = serve_scope_and_sessions(
            mismatch_socket.clone(),
            scope.clone(),
            other_channel.into(),
            expected_channel.into(),
            scope_requests.clone(),
            requests.clone(),
        )
        .await;
        let mismatch_config = Config {
            daemon: thegn_core::config::DaemonConfig {
                socket: mismatch_socket.display().to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mismatch = call_output(&mismatch_config, "sessions.list", None, None, true)
            .await
            .unwrap_err();
        let stderr = crate::user_error_message(&mismatch);
        assert!(stderr.contains(expected_channel));
        assert!(stderr.contains(other_channel));
        assert!(
            stderr.contains("matching thegn instance (`thegn --instance <name>`) or socket"),
            "{stderr}"
        );
        assert_eq!(scope_requests.load(Ordering::SeqCst), 1);
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        mismatch_server.abort();

        let matching_socket = temp.path().join("matching.sock");
        let matching_scope_requests = Arc::new(AtomicUsize::new(0));
        let matching_server = serve_scope_and_sessions(
            matching_socket.clone(),
            scope.clone(),
            expected_channel.into(),
            other_channel.into(),
            matching_scope_requests.clone(),
            requests.clone(),
        )
        .await;
        let matching_config = Config {
            daemon: thegn_core::config::DaemonConfig {
                socket: matching_socket.display().to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        let reply = call_output(&matching_config, "sessions.list", None, None, true)
            .await
            .unwrap();
        assert_eq!(reply["instance"]["state_scope"], scope);
        assert_eq!(reply["instance"]["channel"], expected_channel);
        assert_eq!(reply["result"][0]["id"], "server-session");
        assert_eq!(matching_scope_requests.load(Ordering::SeqCst), 1);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        matching_server.abort();
    }

    #[cfg(unix)]
    struct KeyRecordingDaemon {
        /// Every request that arrived, the identity probe included.
        requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// The key each `worktrees.create` carried.
        keys: std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>,
        server: tokio::task::JoinHandle<()>,
    }

    /// Serve the identity probe and `worktrees.create` on `socket`.
    #[cfg(unix)]
    fn key_recording_daemon(socket: &std::path::Path) -> KeyRecordingDaemon {
        use axum::{
            Json, Router,
            http::HeaderMap,
            routing::{get, post},
        };
        use std::sync::{Arc, Mutex, atomic::AtomicUsize, atomic::Ordering};

        let requests = Arc::new(AtomicUsize::new(0));
        let keys = Arc::new(Mutex::new(Vec::new()));
        let scope = crate::daemon::scope_aliases()[0].clone();
        let channel = crate::channel_state::current().as_str();
        let count = requests.clone();
        let seen = keys.clone();
        let app = Router::new()
            .route(
                "/health",
                get(|| async { Json(serde_json::json!({ "ok": true })) }),
            )
            .route(
                "/daemon/scope",
                get(move || async move {
                    Json(serde_json::json!({ "scope": scope, "channel": channel }))
                }),
            )
            .route(
                "/v1/worktrees",
                post(move |headers: HeaderMap| async move {
                    seen.lock().unwrap().push(
                        headers
                            .get("idempotency-key")
                            .map(|value| value.to_str().unwrap().to_owned()),
                    );
                    Json(serde_json::json!({ "branch": "feature-a" }))
                }),
            )
            .layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    count.fetch_add(1, Ordering::SeqCst);
                    next.run(request)
                },
            ));
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                thegn_svc::ipc::IpcListener::Unix(listener),
                app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
            )
            .await
            .unwrap();
        });
        KeyRecordingDaemon {
            requests,
            keys,
            server,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn api_call_checks_the_idempotency_key_before_connecting_and_then_sends_it() {
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().unwrap();
        let _state = crate::testenv::IsolatedState::with_env_unset(
            &[],
            &["THEGN_CONTROL_ADDR", "THEGN_CONTROL_TOKEN", "THEGN_SANDBOX"],
        );
        let socket = temp.path().join("keys.sock");
        let KeyRecordingDaemon {
            requests,
            keys,
            server,
        } = key_recording_daemon(&socket);
        let config = Config {
            daemon: thegn_core::config::DaemonConfig {
                socket: socket.display().to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        let key = "AbCdEfGhIjKlMnOpQrStUv";
        let params = Some(r#"{"branch":"feature-a","repo":"/r"}"#);

        // (capability, key, what the refusal must say)
        for (cap, bad, want) in [
            ("worktrees.create", "too-short", "22 to 32"),
            ("worktrees.create", "not/url/safe/characters", "22 to 32"),
            ("sessions.input", "too-short", "16 to 64"),
            ("worktrees.list", key, "does not accept"),
        ] {
            let error = call_output(&config, cap, None, Some(bad), false)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(cap), "{error}");
            assert!(error.contains(want), "{error}");
        }
        assert_eq!(requests.load(Ordering::SeqCst), 0, "refused locally");

        for sent in [Some(key), None] {
            call_output(&config, "worktrees.create", params, sent, false)
                .await
                .unwrap();
        }
        assert_eq!(*keys.lock().unwrap(), [Some(key.to_owned()), None]);
        server.abort();
    }

    #[test]
    fn cli_ledger_includes_the_event_tail_projection() {
        assert!(super::super::session::cli_control_caps().contains(&"events.subscribe"));
    }

    #[test]
    fn coverage_report_uses_the_session_registry_and_one_document_shape() {
        let report = coverage_report();
        let expected = thegn_core::capability::ledger(
            thegn_core::capability::Surface::Cli,
            &super::super::session::cli_control_caps(),
        );
        let actual = report
            .surfaces
            .iter()
            .find(|ledger| ledger.surface == thegn_core::capability::Surface::Cli)
            .expect("coverage report includes the CLI surface");
        assert_eq!(actual, &expected);

        let json = coverage_json(&report);
        assert!(
            json["revision"]
                .as_str()
                .is_some_and(|revision| !revision.is_empty())
        );
        assert_eq!(
            json["schema_version"].as_u64(),
            Some(COVERAGE_SCHEMA_VERSION as u64)
        );
        assert!(coverage_text(&report).starts_with("revision: "));
        assert!(
            coverage_text(&report)
                .contains(&format!("schema_version: {}", COVERAGE_SCHEMA_VERSION))
        );
    }

    #[test]
    fn every_advertised_plugin_host_call_has_a_generic_control_route() {
        for cap in thegn_core::plugin_api::plugin_host_call_caps() {
            let (method, _) = thegn_svc::control::routes::api_call_for(cap)
                .unwrap_or_else(|| panic!("plugin host.call {cap} has no generic control route"));
            assert_ne!(method, "WS", "streaming cap {cap} cannot be a host.call");
        }
        assert!(
            !thegn_core::plugin_api::plugin_host_call_caps().contains(&"launch.preset"),
            "CLI-first launch.preset stays excluded until its control route lands"
        );
    }

    #[test]
    fn coverage_json_reports_each_gaps_disposition() {
        let json = coverage_json(&coverage_report());
        let surfaces = json["surfaces"].as_array().expect("surface list");
        for surface in surfaces {
            let dispositions = surface["excused_by_disposition"]
                .as_object()
                .expect("disposition counts");
            let count: usize = dispositions
                .values()
                .map(|value| value.as_u64().expect("count") as usize)
                .sum();
            assert_eq!(
                count,
                surface["excused"].as_u64().expect("excused") as usize
            );
        }
        let http = surfaces
            .iter()
            .find(|surface| surface["surface"] == "http")
            .expect("HTTP ledger");
        let gap = |id: &str| {
            http["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .find(|gap| gap["capability"] == id)
                .expect("gap present")
        };
        assert!(
            http["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .all(|gap| gap["capability"] != "doctor.bundle")
        );
        assert_eq!(gap("secret.set")["disposition"], "unsafe");
        assert!(gap("secret.set")["review"].is_null());
    }

    #[test]
    fn coverage_json_gives_every_narrowed_row_a_reason() {
        use thegn_core::capability::{CATALOG, SurfaceSet};
        let json = coverage_json(&coverage_report());
        let rows = json["restricted"].as_array().expect("restricted list");
        let narrowed = CATALOG
            .iter()
            .filter(|c| c.surfaces() != SurfaceSet::ALL)
            .count();
        assert_eq!(rows.len(), narrowed);
        for row in rows {
            let has_reason = |key: &str| row[key].as_str().is_some_and(|why| !why.is_empty());
            assert!(
                has_reason("restricted_because") || has_reason("plugin_excluded_because"),
                "{row}"
            );
        }
        let row = |id: &str| rows.iter().find(|row| row["capability"] == id);
        // Declared narrowing and plugin exclusion are reported separately.
        let ticket = row("auth.ws_ticket").expect("auth.ws_ticket is narrowed");
        assert!(ticket["restricted_because"].is_string());
        assert!(ticket["plugin_excluded_because"].is_string());
        let attach = row("sessions.attach").expect("streams are narrowed");
        assert!(
            attach["plugin_excluded_because"]
                .as_str()
                .unwrap()
                .contains("SR-39")
        );
        // Rows that reach every door are not listed.
        assert!(row("sessions.list").is_none());
        assert!(row("worktrees.create").is_none());
        let text = coverage_text(&coverage_report());
        assert!(text.contains("restricted rows"));
        assert!(
            text.lines()
                .any(|line| line.trim_start().starts_with("auth.ws_ticket"))
        );
    }

    #[test]
    fn coverage_json_reports_dogfooding_ratchet_counts() {
        let json = coverage_json(&coverage_report());
        let counts = json["dogfooding_ratchets"]
            .as_object()
            .expect("dogfooding ratchet counts");
        for (name, contents) in [
            (
                "api-bypass",
                include_str!("../../../../test/api-bypass-ratchet.txt"),
            ),
            (
                "frontend-db",
                include_str!("../../../../test/frontend-db-ratchet.txt"),
            ),
            (
                "frontend-git",
                include_str!("../../../../test/frontend-git-ratchet.txt"),
            ),
            (
                "cli-direct-connect",
                include_str!("../../../../test/cli-direct-connect-ratchet.txt"),
            ),
            (
                "gui-direct-io",
                include_str!("../../../../test/gui-direct-io-ratchet.txt"),
            ),
            (
                "gui-route-literal",
                include_str!("../../../../test/gui-route-literal-ratchet.txt"),
            ),
        ] {
            let expected = contents
                .lines()
                .map(str::trim_end)
                .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
                .collect::<std::collections::HashSet<_>>()
                .len() as u64;
            assert_eq!(counts[name].as_u64(), Some(expected), "count for {name}");
        }
    }

    #[test]
    fn ratchet_count_ignores_comments_blanks_and_duplicate_entries() {
        let contents = "# header\n\npath/a  \npath/b\npath/a\t\n  # comment\n";
        assert_eq!(ratchet_count(contents), 2);
        // Only trailing space is trimmed, exactly as test/ratchet.sh does.
        assert_eq!(ratchet_count("path/a\n path/a\n"), 2);
    }

    #[test]
    fn coverage_text_lists_the_disposition_column() {
        let text = coverage_text(&coverage_report());
        assert!(text.lines().any(|line| {
            line.split_whitespace()
                .take(4)
                .eq(["http", "secret.set", "unsafe", "-"])
        }));
        // `doctor.bundle` is a narrowed row (listed below), never a gap.
        let gaps = text.split("\nrestricted rows").next().unwrap();
        assert!(!gaps.lines().any(|line| line.contains("doctor.bundle")));
    }
}
