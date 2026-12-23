//! Merge upstream `tools/list` replies into one namespaced, filtered table.
//!
//! For each *exposed* upstream, every tool that its `proxy.tools` filter admits
//! is re-advertised under `<upstream>__<tool>` carrying the upstream's own
//! schema, and a route back to `(upstream, original tool)` is recorded. Tools
//! the filter hides are neither advertised nor routable. The result is what
//! `tools/list` returns and what `tools/call` looks names up in — both derived
//! from the one pass here, so discovery and invocation can never disagree.

use super::filter::tool_exposed;
use super::namespaced;
use super::route::ToolRoute;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// One upstream's contribution to the aggregate.
pub struct UpstreamTools<'a> {
    /// The `[mcp_servers.<name>]` key (the namespace prefix).
    pub name: &'a str,
    /// The upstream's `tools/list` result — either `{ "tools": [ … ] }` or a
    /// bare `[ … ]` array of tool entries.
    pub tools: &'a Value,
    /// The `proxy.tools` glob list (default-deny: empty ⇒ nothing exposed).
    pub exposure: &'a [String],
}

/// Per-upstream exposed/hidden breakdown, for `mcp list`, `status`, doctor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamSummary {
    pub name: String,
    pub exposed: Vec<String>,
    pub hidden: Vec<String>,
    /// Namespaced names dropped because another upstream owns them: a prior
    /// claimant, or a sibling whose configured name the tool name would reach
    /// into (`a` advertising `b__c` vs upstream `a__b`). Rare, but reported,
    /// not silently lost.
    pub collisions: Vec<String>,
    /// Advertised tool entries dropped because their raw name or the joined
    /// `<upstream>__<tool>` name is outside the MCP tool-name charset
    /// (`[A-Za-z0-9_.-]`, 1–128 bytes). Counted, not listed: the names are
    /// untrusted upstream bytes (control characters, escapes).
    pub invalid: usize,
}

/// The merged, filtered, namespaced tool surface.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Aggregate {
    /// `tools/list` entries (namespaced names, upstream schemas).
    pub tools: Vec<Value>,
    /// Namespaced tool name → owning upstream + original tool name.
    pub routes: BTreeMap<String, ToolRoute>,
    /// Per-upstream policy breakdown.
    pub summary: Vec<UpstreamSummary>,
}

impl Aggregate {
    /// Resolve a `tools/call` name to its route, or `None` if the name is not
    /// an exposed/advertised tool (⇒ the caller answers an unknown-tool error;
    /// nothing is forwarded to any upstream).
    pub fn route(&self, name: &str) -> Option<&ToolRoute> {
        self.routes.get(name)
    }

    /// The advertised tool count.
    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }
}

/// Extract the tool-entry array from a `tools/list` result (`{ "tools": [...] }`
/// or a bare array). An unexpected shape yields an empty slice — a malformed or
/// hostile upstream contributes nothing rather than corrupting the aggregate.
fn tool_entries(result: &Value) -> &[Value] {
    if let Some(arr) = result.get("tools").and_then(Value::as_array) {
        arr
    } else if let Some(arr) = result.as_array() {
        arr
    } else {
        &[]
    }
}

/// The longest MCP tool name the proxy re-advertises.
const MAX_TOOL_NAME_LEN: usize = 128;

/// Whether an upstream-advertised tool name is inside the MCP tool-name
/// charset (`[A-Za-z0-9_.-]`, 1–128 bytes). Tool names are untrusted network
/// input that the proxy re-advertises to every wired agent.
fn valid_tool_name(tool: &str) -> bool {
    !tool.is_empty()
        && tool.len() <= MAX_TOOL_NAME_LEN
        && tool
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Whether `sibling`'s configured namespace owns `ns` relative to `owner`: a
/// configured upstream named `<owner>__<x>` owns every `<owner>__<x>__*` name.
fn in_sibling_namespace(ns: &str, owner: &str, sibling: &str) -> bool {
    sibling.len() > owner.len()
        && ns
            .strip_prefix(sibling)
            .is_some_and(|rest| rest.starts_with("__"))
}

/// Whether `ns` (upstream `owner`'s namespaced tool) falls inside a sibling
/// upstream's namespace: a configured upstream named `<owner>__<x>` owns every
/// `<owner>__<x>__*` name, so `owner`'s untrusted tool `<x>__<y>` must not
/// shadow it, whatever the processing order. `reserved` carries configured
/// sibling names with no live contribution (withheld context, failed
/// handshake), so an unavailable sibling's namespace stays protected too.
fn intrudes_on_sibling(
    ns: &str,
    owner: &str,
    upstreams: &[UpstreamTools],
    reserved: &[&str],
) -> bool {
    upstreams
        .iter()
        .any(|other| in_sibling_namespace(ns, owner, other.name))
        || reserved
            .iter()
            .any(|other| in_sibling_namespace(ns, owner, *other))
}

/// Aggregate every upstream's exposed tools into one table. Upstreams are
/// processed in the given order; on a namespaced-name collision the first
/// claimant wins and the later one is recorded in that upstream's summary —
/// except that a tool name never claims a name inside a sibling upstream's
/// configured namespace (see `intrudes_on_sibling`).
pub fn aggregate(upstreams: &[UpstreamTools]) -> Aggregate {
    aggregate_with_reserved(upstreams, &[])
}

/// Like [`aggregate`], but also reserves every name in `reserved` as a configured
/// sibling namespace even when that sibling has no live contribution in
/// `upstreams`. The host passes all configured exposed server names here before
/// resolving or spawning them so a failed or withheld sibling stays protected.
pub fn aggregate_with_reserved(upstreams: &[UpstreamTools], reserved: &[&str]) -> Aggregate {
    let mut agg = Aggregate::default();
    for up in upstreams {
        let mut exposed = Vec::new();
        let mut hidden = Vec::new();
        let mut collisions = Vec::new();
        let mut invalid = 0;
        for entry in tool_entries(up.tools) {
            let Some(tool) = entry.get("name").and_then(Value::as_str) else {
                continue; // a nameless tool entry can't be routed — drop it.
            };
            if !valid_tool_name(tool) {
                invalid += 1;
                continue;
            }
            if !tool_exposed(up.exposure, tool) {
                hidden.push(tool.to_string());
                continue;
            }
            let ns = namespaced(up.name, tool);
            if !valid_tool_name(&ns) {
                invalid += 1;
                continue;
            }
            if agg.routes.contains_key(&ns)
                || intrudes_on_sibling(&ns, up.name, upstreams, reserved)
            {
                collisions.push(ns);
                continue;
            }
            // Re-advertise with the namespaced name, keeping the upstream's
            // description + inputSchema verbatim.
            let mut advertised = entry.clone();
            if let Value::Object(map) = &mut advertised {
                map.insert("name".to_string(), json!(ns));
            }
            agg.routes.insert(
                ns,
                ToolRoute {
                    upstream: up.name.to_string(),
                    tool: tool.to_string(),
                },
            );
            agg.tools.push(advertised);
            exposed.push(tool.to_string());
        }
        agg.summary.push(UpstreamSummary {
            name: up.name.to_string(),
            exposed,
            hidden,
            collisions,
            invalid,
        });
    }
    agg
}

/// The proxy's `initialize` result: merged capabilities advertising `tools`
/// with `listChanged` (so a reconcile can push `notifications/tools/
/// list_changed` and connected agents refresh). The proxy fixes a stable
/// protocol version rather than negotiating per-upstream — upstream protocol
/// quirks stay behind the proxy.
pub fn initialize_result() -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "capabilities": { "tools": { "listChanged": true } },
        "serverInfo": {
            "name": super::PROXY_SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> Value {
        json!({ "name": name, "description": format!("{name} tool"),
                "inputSchema": { "type": "object" } })
    }

    fn up<'a>(name: &'a str, tools: &'a Value, exposure: &'a [String]) -> UpstreamTools<'a> {
        UpstreamTools {
            name,
            tools,
            exposure,
        }
    }

    fn pats(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn two_upstreams_same_tool_namespaced_and_routed() {
        let a_tools = json!({ "tools": [tool("search")] });
        let b_tools = json!({ "tools": [tool("search")] });
        let star = pats(&["*"]);
        let agg = aggregate(&[up("a", &a_tools, &star), up("b", &b_tools, &star)]);

        let names: Vec<&str> = agg
            .tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["a__search", "b__search"]);
        // Each carries its own schema.
        assert_eq!(agg.tools[0]["description"], "search tool");
        // Routing resolves to the owning upstream + original name.
        assert_eq!(
            agg.route("a__search").unwrap(),
            &ToolRoute {
                upstream: "a".into(),
                tool: "search".into()
            }
        );
        assert_eq!(agg.route("b__search").unwrap().upstream, "b");
    }

    #[test]
    fn default_deny_undeclared_upstream_contributes_nothing() {
        let tools = json!({ "tools": [tool("search"), tool("delete")] });
        let agg = aggregate(&[up("git", &tools, &[])]); // no exposure
        assert!(agg.tools.is_empty());
        assert!(agg.routes.is_empty());
        assert_eq!(agg.summary[0].exposed, Vec::<String>::new());
        assert_eq!(agg.summary[0].hidden, ["search", "delete"]);
    }

    #[test]
    fn filtered_tool_is_absent_and_unroutable() {
        let tools = json!({ "tools": [tool("read_page"), tool("delete_page")] });
        let agg = aggregate(&[up("wiki", &tools, &pats(&["read_*"]))]);
        let names: Vec<&str> = agg
            .tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["wiki__read_page"]);
        // The hidden tool is not routable even by its exact namespaced name.
        assert!(agg.route("wiki__delete_page").is_none());
        assert_eq!(agg.summary[0].exposed, ["read_page"]);
        assert_eq!(agg.summary[0].hidden, ["delete_page"]);
    }

    #[test]
    fn accepts_bare_array_tools_list() {
        let tools = json!([tool("a"), tool("b")]);
        let agg = aggregate(&[up("x", &tools, &pats(&["*"]))]);
        assert_eq!(agg.tool_count(), 2);
    }

    #[test]
    fn malformed_tools_list_yields_nothing() {
        let tools = json!({ "not_tools": 3 });
        let agg = aggregate(&[up("x", &tools, &pats(&["*"]))]);
        assert!(agg.tools.is_empty());
        // A nameless entry is dropped too.
        let tools = json!({ "tools": [{ "description": "no name" }, tool("ok")] });
        let agg = aggregate(&[up("x", &tools, &pats(&["*"]))]);
        assert_eq!(agg.tool_count(), 1);
        assert_eq!(agg.tools[0]["name"], "x__ok");
    }

    #[test]
    fn namespaced_collision_keeps_first_and_reports() {
        // Distinct configured upstreams can also collide after namespacing
        // (for example `a` tool `b__c` vs `a__b` tool `c`, covered below);
        // exercise the first-claimant rule with a duplicated input entry.
        let a = json!({ "tools": [tool("c"), tool("c")] });
        let star = pats(&["*"]);
        let agg = aggregate(&[up("a", &a, &star)]);
        assert_eq!(agg.tool_count(), 1, "first claimant wins");
        assert_eq!(agg.route("a__c").unwrap().upstream, "a");
        // The loser is recorded, not silently lost.
        assert_eq!(agg.summary[0].collisions, ["a__c"]);
    }

    #[test]
    fn tool_name_cannot_shadow_a_sibling_upstreams_namespace() {
        // Upstream "a" tool "b__c" and upstream "a__b" tool "c" both namespace
        // to "a__b__c". The advertised tool name is untrusted; the configured
        // upstream name is not — so "a__b" owns it, in either order.
        let a = json!({ "tools": [tool("b__c"), tool("ok")] });
        let ab = json!({ "tools": [tool("c")] });
        let star = pats(&["*"]);
        for agg in [
            aggregate(&[up("a", &a, &star), up("a__b", &ab, &star)]),
            aggregate(&[up("a__b", &ab, &star), up("a", &a, &star)]),
        ] {
            assert_eq!(agg.route("a__b__c").unwrap().upstream, "a__b");
            assert_eq!(agg.route("a__b__c").unwrap().tool, "c");
            assert_eq!(agg.route("a__ok").unwrap().upstream, "a");
            assert_eq!(agg.tool_count(), 2);
            let a_summary = agg.summary.iter().find(|s| s.name == "a").unwrap();
            assert_eq!(a_summary.collisions, ["a__b__c"]);
        }
    }

    #[test]
    fn tool_names_outside_the_mcp_charset_are_dropped_and_counted() {
        let long = "x".repeat(MAX_TOOL_NAME_LEN + 1);
        let tools = json!({ "tools": [
            tool("read_ok"),
            tool("v1.search-docs"),
            tool("read_\u{1b}]52;c;cHduZWQ=\u{7}"),
            tool("read_line\nbreak"),
            tool(""),
            tool(&long),
        ] });
        let agg = aggregate(&[up("x", &tools, &pats(&["*"]))]);
        let names: Vec<&str> = agg
            .tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["x__read_ok", "x__v1.search-docs"]);
        assert_eq!(agg.summary[0].invalid, 4);
        assert!(agg.summary[0].hidden.is_empty());
    }

    #[test]
    fn unavailable_sibling_namespace_stays_reserved() {
        let a = json!({ "tools": [tool("b__c"), tool("ok")] });
        let star = pats(&["*"]);
        // `a__b` is configured but has no live contribution, so `a`'s `b__c`
        // must not be advertised or routable as `a__b__c`.
        let agg = aggregate_with_reserved(&[up("a", &a, &star)], &["a", "a__b"]);
        let names: Vec<&str> = agg
            .tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["a__ok"]);
        assert!(agg.route("a__b__c").is_none());
        assert_eq!(agg.summary[0].collisions, ["a__b__c"]);
    }

    #[test]
    fn joined_tool_name_is_validated_after_namespacing() {
        // Upstream `x` adds a 3-byte `x__` prefix: 125 raw bytes is the exact
        // 128-byte advertised boundary; 126 raw bytes is over it.
        let fits = "a".repeat(MAX_TOOL_NAME_LEN - "x__".len());
        let too_long = "a".repeat(MAX_TOOL_NAME_LEN - "x__".len() + 1);
        let tools = json!({ "tools": [tool(&fits), tool(&too_long)] });
        let agg = aggregate(&[up("x", &tools, &pats(&["*"]))]);
        let expected = format!("x__{fits}");
        assert_eq!(expected.len(), MAX_TOOL_NAME_LEN);
        let names: Vec<&str> = agg
            .tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, [expected.as_str()]);
        assert!(agg.route(&expected).is_some());
        assert!(agg.route(&format!("x__{too_long}")).is_none());
        assert_eq!(agg.summary[0].invalid, 1);
        assert!(agg.summary[0].hidden.is_empty());
        // A direct-launch server label with `/` is allowed as a settings key
        // but cannot become an advertised proxy tool name.
        let docs = json!({ "tools": [tool("read")] });
        let agg = aggregate(&[up("ops/docs", &docs, &pats(&["*"]))]);
        assert!(agg.tools.is_empty());
        assert!(agg.routes.is_empty());
        assert!(agg.summary[0].exposed.is_empty());
        assert_eq!(agg.summary[0].invalid, 1);
    }

    #[test]
    fn initialize_advertises_tools_list_changed() {
        let init = initialize_result();
        assert_eq!(init["capabilities"]["tools"]["listChanged"], true);
        assert_eq!(init["serverInfo"]["name"], super::super::PROXY_SERVER_NAME);
    }

    #[test]
    fn empty_upstreams_empty_aggregate() {
        let agg = aggregate(&[]);
        assert!(agg.tools.is_empty());
        assert!(agg.summary.is_empty());
        assert!(agg.route("x__y").is_none());
    }
}
