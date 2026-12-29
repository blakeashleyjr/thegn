//! The aggregation hub: owns the live upstream children, builds the merged
//! tool table via the pure core, and serves the JSON-RPC surface an agent talks
//! to (`initialize` / `tools/list` / `tools/call`).
//!
//! This is the in-process aggregator `thegn mcp proxy` runs (and the standalone
//! fallback the spec mandates when no daemon is reachable). It is deliberately
//! synchronous — the agent drives one request at a time over stdio — so the
//! whole thing is `std::process` + threads, no tokio.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde_json::{Value, json};
use thegn_core::config::Config;
use thegn_core::mcp::proxy::aggregate::{
    Aggregate, UpstreamSummary, UpstreamTools, aggregate_with_reserved,
};
use thegn_core::mcp::proxy::partition::{WorktreeContext, expand_spec};
use thegn_core::mcp::proxy::{filter, initialize_result, route};

use super::upstream::Upstream;

/// One upstream's outcome, for `status` / `mcp list` / doctor. An upstream that
/// is withheld (scope/placeholder) or failed to spawn is reported, not hidden —
/// the whole point of the hub is inspectable policy.
#[derive(Debug, Clone)]
pub struct UpstreamReport {
    pub name: String,
    pub scope: String,
    pub partition_key: Option<String>,
    pub running: bool,
    pub breaker: String,
    pub health_age_ms: Option<i64>,
    pub exposed: Vec<String>,
    pub hidden: Vec<String>,
    /// Tools dropped because their raw or joined advertised name is invalid.
    /// Counted, never echoed: raw upstream names are untrusted bytes.
    pub invalid: usize,
    /// Tools dropped because their namespaced name collided with another
    /// upstream or a sibling's configured namespace.
    pub collisions: usize,
    /// Withheld because its scope/placeholders could not be satisfied here.
    pub withheld_reason: Option<String>,
    /// Failed to spawn / resolve a secret (running is false; tools absent).
    pub error: Option<String>,
}

/// The live aggregation hub for one connection context.
pub struct Hub {
    upstreams: Vec<Upstream>,
    aggregate: Aggregate,
    reports: Vec<UpstreamReport>,
    /// Every configured exposed server name for this hub, reserved as a
    /// namespace owner before any server is resolved or spawned.
    reserved_names: Vec<String>,
    request_timeout: Duration,
}

impl Hub {
    /// Build a hub from config for the given worktree context: for every
    /// *exposed* server, derive its instance (partition + placeholder
    /// expansion), resolve its env secret-refs, spawn it, and merge its tools.
    /// A withheld or unspawnable upstream degrades to "its tools absent" — the
    /// endpoint never fails to come up.
    pub fn build(cfg: &Config, ctx: &WorktreeContext) -> Hub {
        Self::build_selected(
            cfg,
            ctx,
            &ServerSelection::default_for(&cfg.mcp_proxy.profiles),
            &EnvSource::Local,
        )
    }

    /// [`Hub::build`] restricted to `selection`: the default hub excludes every
    /// profiled server, a `--profile` hub serves only that profile's servers.
    /// Default-deny (`proxy.tools`) still applies inside either.
    ///
    /// `env` says where each server's env comes from: resolved here
    /// ([`EnvSource::Local`], the default hub) or handed over by the daemon
    /// ([`EnvSource::Daemon`], a `--profile` hub, THE-2222) — in which case
    /// nothing is resolved locally and a server the daemon did not answer
    /// for is reported as an error, never spawned with a local fallback.
    pub fn build_selected(
        cfg: &Config,
        ctx: &WorktreeContext,
        selection: &ServerSelection,
        env_source: &EnvSource,
    ) -> Hub {
        let pcfg = &cfg.mcp_proxy;
        let breaker_cfg = pcfg.breaker_config();
        let timeout = Duration::from_secs(pcfg.request_timeout_secs.max(1));

        let mut upstreams: Vec<Upstream> = Vec::new();
        let mut reports: Vec<UpstreamReport> = Vec::new();
        let mut reserved_names = Vec::new();
        for (name, srv) in &cfg.mcp_servers {
            if selection.includes(name) && srv.is_proxy_exposed() {
                reserved_names.push(name.clone());
            }
        }

        for (name, srv) in &cfg.mcp_servers {
            if !selection.includes(name) {
                continue; // another profile's server (or not in this profile).
            }
            if !srv.is_proxy_exposed() {
                continue; // default-deny: not opted in.
            }
            let scope = srv.exposure().scope.as_str().to_string();

            let spec = match expand_spec(name, srv, ctx) {
                Ok(s) => s,
                Err(withheld) => {
                    reports.push(UpstreamReport {
                        name: name.clone(),
                        scope,
                        partition_key: None,
                        running: false,
                        breaker: "n/a".into(),
                        health_age_ms: None,
                        exposed: Vec::new(),
                        hidden: Vec::new(),
                        invalid: 0,
                        collisions: 0,
                        withheld_reason: Some(withheld.reason),
                        error: None,
                    });
                    continue;
                }
            };

            // Resolve env secret-refs at spawn — the agent never sees them.
            let resolved = match env_source {
                EnvSource::Local => super::resolve_server_env(name, &spec.env),
                EnvSource::Daemon(reply) => reply.env_for(name),
            };
            let env = match resolved {
                Ok(env) => env,
                Err(e) => {
                    reports.push(UpstreamReport {
                        name: name.clone(),
                        scope,
                        partition_key: Some(spec.partition_key.clone()),
                        running: false,
                        breaker: "n/a".into(),
                        health_age_ms: None,
                        exposed: Vec::new(),
                        hidden: Vec::new(),
                        invalid: 0,
                        collisions: 0,
                        withheld_reason: None,
                        error: Some(e),
                    });
                    continue;
                }
            };

            match Upstream::spawn(
                name,
                &spec.argv,
                &env,
                spec.exposure.clone(),
                breaker_cfg,
                timeout,
            ) {
                Ok(up) => {
                    reports.push(UpstreamReport {
                        name: name.clone(),
                        scope,
                        partition_key: Some(spec.partition_key.clone()),
                        running: true,
                        breaker: "closed".into(),
                        health_age_ms: None,
                        exposed: Vec::new(), // filled from the aggregate below
                        hidden: Vec::new(),
                        invalid: 0,
                        collisions: 0,
                        withheld_reason: None,
                        error: None,
                    });
                    upstreams.push(up);
                }
                Err(e) => reports.push(UpstreamReport {
                    name: name.clone(),
                    scope,
                    partition_key: Some(spec.partition_key.clone()),
                    running: false,
                    breaker: "n/a".into(),
                    health_age_ms: None,
                    exposed: Vec::new(),
                    hidden: Vec::new(),
                    invalid: 0,
                    collisions: 0,
                    withheld_reason: None,
                    error: Some(e),
                }),
            }
        }

        let mut hub = Hub {
            upstreams,
            aggregate: Aggregate::default(),
            reports,
            reserved_names,
            request_timeout: timeout,
        };
        hub.rebuild_aggregate();
        hub
    }

    /// Rebuild the aggregate from the running upstreams' cached tool lists and
    /// fold the exposed/hidden breakdown back onto the reports.
    fn rebuild_aggregate(&mut self) {
        let inputs: Vec<UpstreamTools> = self
            .upstreams
            .iter()
            .map(|u| UpstreamTools {
                name: &u.name,
                tools: u.tools(),
                exposure: &u.exposure,
            })
            .collect();
        // Reserve every configured exposed server name, including siblings
        // that failed to spawn or were withheld, so an available upstream
        // cannot impersonate their namespace.
        let agg = {
            let reserved: Vec<&str> = self.reserved_names.iter().map(String::as_str).collect();
            aggregate_with_reserved(&inputs, &reserved)
        };
        // Fold per-upstream policy breakdown onto the reports.
        for UpstreamSummary {
            name,
            exposed,
            hidden,
            collisions,
            invalid,
        } in &agg.summary
        {
            if let Some(r) = self.reports.iter_mut().find(|r| &r.name == name) {
                r.exposed = exposed.clone();
                r.hidden = hidden.clone();
                r.collisions = collisions.len();
                r.invalid = *invalid;
            }
        }
        self.aggregate = agg;
    }

    /// Per-upstream reports (for `status` / `mcp list` / doctor).
    pub fn reports(&self, now_ms: i64) -> Vec<UpstreamReport> {
        let mut reports = self.reports.clone();
        for r in &mut reports {
            if r.running
                && let Some(u) = self.upstreams.iter().find(|u| u.name == r.name)
            {
                r.breaker = u.breaker_state(now_ms).as_str().to_string();
                r.health_age_ms = u.health_age_ms();
            }
        }
        reports
    }

    /// The advertised tool count (post-filter, post-namespace).
    pub fn tool_count(&self) -> usize {
        self.aggregate.tool_count()
    }

    /// Handle one JSON-RPC request, returning the response value — or `None` for
    /// a notification (no `id`), which gets no reply.
    pub fn handle(&mut self, req: &Value) -> Option<Value> {
        if !req.is_object() {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "Invalid Request" },
            }));
        }
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        // Notifications (no id) get no response.
        let id = id?;
        let result = match method {
            "initialize" => Ok(initialize_result()),
            "tools/list" => Ok(json!({ "tools": self.aggregate.tools.clone() })),
            "tools/call" => self.tools_call(req.get("params").unwrap_or(&Value::Null)),
            // The proxy aggregates tools only (v1); answer the other list verbs
            // with empty sets so a strict client does not error.
            "resources/list" => Ok(json!({ "resources": [] })),
            "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            "ping" => Ok(json!({})),
            other => Err((-32601, format!("method not found: {other}"), None)),
        };
        Some(match result {
            Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
            Err((code, msg, data)) => rpc_error_response(id, code, msg, data),
        })
    }

    fn tools_call(&mut self, params: &Value) -> Result<Value, (i32, String, Option<Value>)> {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or(Value::Object(Default::default()));
        // Route is a table lookup — a filtered/unknown name never reaches an
        // upstream.
        let Some(tr) = self.aggregate.route(name).cloned() else {
            let (code, message) = route::unknown_tool_error(name);
            return Err((code, message, None));
        };
        let now = now_ms();
        let up = self
            .upstreams
            .iter_mut()
            .find(|u| u.name == tr.upstream)
            .ok_or_else(|| {
                let (code, message) = route::breaker_open_error(&tr.upstream);
                (code, message, None)
            })?;
        up.call_tool(&tr.tool, &args, now)
    }

    /// Whether the filter admits a given tool for an upstream (for `mcp list`).
    #[expect(
        dead_code,
        reason = "reserved: unwired mcp-proxy capability, wire-or-remove tracked in THE-16 follow-up"
    )]
    pub fn tool_exposed(patterns: &[String], tool: &str) -> bool {
        filter::tool_exposed(patterns, tool)
    }

    /// The per-request timeout (for diagnostics).
    #[expect(
        dead_code,
        reason = "reserved: unwired mcp-proxy capability, wire-or-remove tracked in THE-16 follow-up"
    )]
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }
}

fn rpc_error_response(id: Value, code: i32, message: String, data: Option<Value>) -> Value {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": error })
}

/// Where a hub's upstream env comes from.
#[derive(Debug, Clone)]
pub enum EnvSource {
    /// Resolve each server's secret refs in this process (the default hub).
    Local,
    /// The daemon's `mcp_proxy.profile_env` answer (a `--profile` hub).
    Daemon(super::ProfileEnvReply),
}

/// Which configured servers one hub serves (`[mcp_proxy.profiles]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerSelection {
    /// The default hub (`thegn mcp proxy`, what every worker gets): every
    /// server EXCEPT those listed in any profile.
    Default { excluded: BTreeSet<String> },
    /// `thegn mcp proxy --profile <p>`: only that profile's servers.
    Profile { members: BTreeSet<String> },
}

impl ServerSelection {
    /// The default selection: excludes every profiled server.
    pub fn default_for(profiles: &BTreeMap<String, Vec<String>>) -> Self {
        Self::Default {
            excluded: profiles.values().flatten().cloned().collect(),
        }
    }

    /// Resolve `--profile`; an unknown profile is an error (never a silent
    /// fallback to the default hub).
    pub fn resolve(
        profiles: &BTreeMap<String, Vec<String>>,
        profile: Option<&str>,
    ) -> anyhow::Result<Self> {
        let Some(name) = profile else {
            return Ok(Self::default_for(profiles));
        };
        match profiles.get(name) {
            Some(members) => Ok(Self::Profile {
                members: members.iter().cloned().collect(),
            }),
            None => {
                let known: Vec<&str> = profiles.keys().map(String::as_str).collect();
                anyhow::bail!(
                    "unknown MCP proxy profile {name:?}: declare [mcp_proxy.profiles] {name} = [...] (known: {})",
                    if known.is_empty() {
                        "none".to_string()
                    } else {
                        known.join(", ")
                    }
                )
            }
        }
    }

    /// Whether server `name` belongs to this hub.
    pub fn includes(&self, name: &str) -> bool {
        match self {
            Self::Default { excluded } => !excluded.contains(name),
            Self::Profile { members, .. } => members.contains(name),
        }
    }
}

/// The daemon-derivable effective instance set: the *global-scope* exposed
/// upstreams (workspace/worktree-scoped upstreams are per-connection and cannot
/// be derived without a shim's context). Used by the daemon's `mcp_proxy.status`
/// / `reload` supervisor — the pure `reconcile` diffs two of these.
pub fn effective_global_instances(
    cfg: &Config,
) -> Vec<thegn_core::mcp::proxy::reconcile::InstanceSpec> {
    use thegn_core::mcp::config::ProxyScope;
    let ctx = WorktreeContext::default();
    let selection = ServerSelection::default_for(&cfg.mcp_proxy.profiles);
    let mut out = Vec::new();
    for (name, srv) in &cfg.mcp_servers {
        if !selection.includes(name) || !srv.is_proxy_exposed() {
            continue;
        }
        if srv.exposure().scope != ProxyScope::Global {
            continue; // scoped instances are created per-connection.
        }
        if let Ok(spec) = expand_spec(name, srv, &ctx) {
            out.push(spec);
        }
    }
    out
}

/// Epoch milliseconds (monotone enough for the breaker's cooldown math).
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{EnvSource, Hub, ServerSelection, effective_global_instances, rpc_error_response};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::time::Duration;
    use thegn_core::mcp::proxy::partition::WorktreeContext;

    fn profiles() -> BTreeMap<String, Vec<String>> {
        BTreeMap::from([
            ("lead".to_string(), vec!["todoist".to_string()]),
            (
                "ops".to_string(),
                vec!["pager".to_string(), "todoist".to_string()],
            ),
        ])
    }

    #[cfg(unix)]
    fn running_report(name: &str) -> super::UpstreamReport {
        super::UpstreamReport {
            name: name.into(),
            scope: "global".into(),
            partition_key: Some("global".into()),
            running: true,
            breaker: "closed".into(),
            health_age_ms: None,
            exposed: Vec::new(),
            hidden: Vec::new(),
            invalid: 0,
            collisions: 0,
            withheld_reason: None,
            error: None,
        }
    }

    #[test]
    fn profile_selection_includes_only_its_servers() {
        let sel = ServerSelection::resolve(&profiles(), Some("lead")).unwrap();
        assert!(sel.includes("todoist"));
        assert!(!sel.includes("pager"));
        assert!(!sel.includes("github"));
    }

    #[test]
    fn default_selection_excludes_every_profiled_server() {
        let sel = ServerSelection::resolve(&profiles(), None).unwrap();
        assert_eq!(sel, ServerSelection::default_for(&profiles()));
        assert!(!sel.includes("todoist"));
        assert!(!sel.includes("pager"));
        assert!(sel.includes("github"));
        // No profiles: the default hub keeps everything.
        assert!(
            ServerSelection::resolve(&BTreeMap::new(), None)
                .unwrap()
                .includes("todoist")
        );
    }

    #[test]
    fn unknown_profile_is_an_error() {
        let err = ServerSelection::resolve(&profiles(), Some("nope")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("unknown MCP proxy profile \"nope\""), "{msg}");
        assert!(msg.contains("lead, ops"), "{msg}");
        assert!(ServerSelection::resolve(&BTreeMap::new(), Some("lead")).is_err());
    }

    #[test]
    fn profiled_servers_leave_the_default_global_set_and_default_deny_holds() {
        let server = |tools: &[&str]| -> thegn_core::mcp::config::McpServerConfig {
            serde_json::from_value(serde_json::json!({
                "command": ["true"],
                "proxy": { "tools": tools },
            }))
            .unwrap()
        };
        let mut cfg = thegn_core::config::Config::default();
        cfg.mcp_servers.insert("todoist".into(), server(&["*"]));
        cfg.mcp_servers.insert("github".into(), server(&["*"]));
        cfg.mcp_servers.insert("hidden".into(), server(&[]));
        cfg.mcp_proxy.profiles = BTreeMap::from([(
            "lead".to_string(),
            vec!["todoist".to_string(), "hidden".to_string()],
        )]);
        let names: Vec<String> = effective_global_instances(&cfg)
            .into_iter()
            .map(|s| s.upstream)
            .collect();
        assert_eq!(names, ["github"]);
        // Inside the profile, default-deny still filters `hidden` (no tools).
        let sel = ServerSelection::resolve(&cfg.mcp_proxy.profiles, Some("lead")).unwrap();
        let exposed: Vec<&str> = cfg
            .mcp_servers
            .iter()
            .filter(|(n, s)| sel.includes(n) && s.is_proxy_exposed())
            .map(|(n, _)| n.as_str())
            .collect();
        assert_eq!(exposed, ["todoist"]);
    }

    #[test]
    fn a_daemon_env_hub_never_resolves_or_spawns_an_unanswered_server() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.mcp_servers.insert(
            "todoist".into(),
            serde_json::from_value(serde_json::json!({
                "command": ["true"],
                "env": { "TOKEN": "keyring:todoist" },
                "proxy": { "tools": ["*"] },
            }))
            .unwrap(),
        );
        cfg.mcp_proxy.profiles = BTreeMap::from([("lead".to_string(), vec!["todoist".into()])]);
        let sel = ServerSelection::resolve(&cfg.mcp_proxy.profiles, Some("lead")).unwrap();
        let hub = Hub::build_selected(
            &cfg,
            &WorktreeContext::default(),
            &sel,
            &EnvSource::Daemon(super::super::ProfileEnvReply::default()),
        );
        let reports = hub.reports(0);
        assert_eq!(reports.len(), 1);
        assert!(!reports[0].running);
        assert_eq!(
            reports[0].error.as_deref(),
            Some("the daemon returned no env for this server")
        );
        assert_eq!(hub.tool_count(), 0);
    }

    #[test]
    fn non_object_json_rpc_values_receive_invalid_request_reply() {
        let mut hub = Hub::build(
            &thegn_core::config::Config::default(),
            &WorktreeContext::default(),
        );

        for request in [json!(5), json!([{"jsonrpc":"2.0","id":1,"method":"ping"}])] {
            let reply = hub
                .handle(&request)
                .expect("invalid requests receive replies");
            assert_eq!(reply["jsonrpc"], "2.0");
            assert_eq!(reply["id"], serde_json::Value::Null);
            assert_eq!(reply["error"]["code"], -32600);
        }
    }

    #[test]
    fn upstream_error_data_is_included_in_the_forwarded_reply() {
        let data = json!({ "reason": "policy" });

        let reply = rpc_error_response(json!(9), 42, "denied".into(), Some(data.clone()));

        assert_eq!(reply["id"], 9);
        assert_eq!(reply["error"]["code"], 42);
        assert_eq!(reply["error"]["message"], "denied");
        assert_eq!(reply["error"]["data"], data);
    }

    #[test]
    #[cfg(unix)]
    fn unavailable_sibling_namespace_cannot_be_impersonated() {
        use super::super::upstream::upstream_with_tools;
        use super::{Aggregate, UpstreamReport};

        let tools = json!({ "tools": [
            { "name": "b__c", "inputSchema": { "type": "object" } },
            { "name": "ok", "inputSchema": { "type": "object" } },
        ] });
        let mut hub = Hub {
            upstreams: vec![upstream_with_tools("a", tools)],
            aggregate: Aggregate::default(),
            reports: vec![
                running_report("a"),
                UpstreamReport {
                    name: "a__b".into(),
                    scope: "workspace".into(),
                    partition_key: None,
                    running: false,
                    breaker: "n/a".into(),
                    withheld_reason: Some("workspace-scoped upstream withheld".into()),
                    ..running_report("a__b")
                },
            ],
            reserved_names: vec!["a".into(), "a__b".into()],
            request_timeout: Duration::from_millis(50),
        };
        hub.rebuild_aggregate();
        let listed = hub
            .handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
            .unwrap();
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["a__ok"]);
        let call = hub
            .handle(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "a__b__c", "arguments": {} },
            }))
            .unwrap();
        assert_eq!(call["error"]["code"], -32601);
        let reports = hub.reports(0);
        let a = reports.iter().find(|r| r.name == "a").unwrap();
        assert_eq!(a.collisions, 1);
    }

    #[test]
    #[cfg(unix)]
    fn reports_carry_invalid_and_collision_counts_without_raw_names() {
        use super::super::upstream::upstream_with_tools;
        use super::Aggregate;

        let tools = json!({ "tools": [
            { "name": "ok" },
            { "name": "ok" },
            { "name": "bad\nname" },
        ] });
        let mut hub = Hub {
            upstreams: vec![upstream_with_tools("a", tools)],
            aggregate: Aggregate::default(),
            reports: vec![running_report("a")],
            reserved_names: vec!["a".into()],
            request_timeout: Duration::from_millis(50),
        };
        hub.rebuild_aggregate();
        let reports = hub.reports(0);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].exposed, ["ok"]);
        assert_eq!(reports[0].invalid, 1);
        assert_eq!(reports[0].collisions, 1);
        let rendered = format!("{reports:?}");
        assert!(!rendered.contains("bad\nname"), "{rendered}");
    }

    #[test]
    #[cfg(unix)]
    fn routed_tool_call_preserves_upstream_error_data_and_safely_maps_code() {
        use super::super::upstream::upstream_with_reply;
        use thegn_core::mcp::proxy::aggregate::{UpstreamTools, aggregate};

        let tools = json!({ "tools": [{ "name": "run" }] });
        let exposure = vec!["*".to_string()];
        let aggregate = aggregate(&[UpstreamTools {
            name: "scripted",
            tools: &tools,
            exposure: &exposure,
        }]);

        for (upstream_code, expected_code) in [(42, 42), (4_294_934_528_i64, -32000)] {
            let data = json!({ "reason": "policy" });
            let upstream = upstream_with_reply(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": { "code": upstream_code, "message": "denied", "data": data },
            }));
            let mut hub = Hub {
                upstreams: vec![upstream],
                aggregate: aggregate.clone(),
                reports: Vec::new(),
                reserved_names: Vec::new(),
                request_timeout: Duration::from_millis(50),
            };
            let reply = hub
                .handle(&json!({
                    "jsonrpc": "2.0",
                    "id": "client-original",
                    "method": "tools/call",
                    "params": { "name": "scripted__run", "arguments": {} },
                }))
                .expect("tools/call receives a response");
            assert_eq!(reply["id"], "client-original");
            assert_eq!(reply["error"]["code"], expected_code);
            assert_eq!(reply["error"]["data"], json!({ "reason": "policy" }));
        }
    }

    #[test]
    #[cfg(unix)]
    fn crashed_upstream_respawns_after_cooldown_with_stable_tool_table() {
        use super::super::upstream::Upstream;
        use super::super::upstream::breaker_timeout_tests::{SERVER_MODE, fake_server_argv};
        use super::Aggregate;
        use thegn_core::mcp::proxy::breaker::BreakerConfig;

        let up = Upstream::spawn(
            "fx",
            &fake_server_argv(),
            &BTreeMap::from([(SERVER_MODE.to_string(), "crash-after-call".to_string())]),
            vec!["*".into()],
            BreakerConfig {
                failure_threshold: 1,
                cooldown_ms: 500,
            },
            Duration::from_secs(2),
        )
        .expect("fake upstream handshake succeeds");
        let mut hub = Hub {
            upstreams: vec![up],
            aggregate: Aggregate::default(),
            reports: vec![running_report("fx")],
            reserved_names: vec!["fx".into()],
            request_timeout: Duration::from_secs(2),
        };
        hub.rebuild_aggregate();
        let list_request = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
        let before = hub.handle(&list_request).expect("tools/list response");

        let call = |id| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "fx__echo", "arguments": {} },
            })
        };
        let first = hub.handle(&call(2)).expect("first call response");
        assert!(first.get("result").is_some(), "{first}");
        let second = hub.handle(&call(3)).expect("second call response");
        assert_eq!(second["error"]["code"], -32000);
        let third = hub.handle(&call(4)).expect("third call response");
        assert!(
            third["error"]["message"]
                .as_str()
                .unwrap()
                .contains("circuit breaker open")
        );

        std::thread::sleep(Duration::from_millis(550));
        let fourth = hub.handle(&call(5)).expect("respawned call response");
        assert!(fourth.get("result").is_some(), "{fourth}");
        assert_eq!(
            hub.handle(&list_request).expect("tools/list response"),
            before
        );
        let report = hub.reports(super::super::now_ms());
        let upstream = report.iter().find(|r| r.name == "fx").expect("fx report");
        assert_eq!(upstream.breaker, "closed");
        assert!(upstream.health_age_ms.is_some());
    }
}
