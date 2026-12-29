//! `DocsRouter` — a read-only, Context7-style MCP surface that lets an external
//! coding agent *understand thegn*: search and read the in-app help corpus, see
//! the generated keybindings / config-reference pages, inspect the user's
//! current (secret-redacted) config, and trace how a config key resolves.
//!
//! Read-only and DB-free by design, so it is safe to hand to any agent. It
//! speaks the JSON-RPC envelope in [`super::protocol`], and the host drives it
//! over stdio (`thegn mcp serve`).
//!
//! Purity: the router does no I/O. The host injects the built
//! [`HelpRegistry`], the serialized config `Value` (masked here, on
//! construction), extra long-form docs, a fuzzy `ranker`, and an `explain`
//! closure (so config-file I/O stays in the host, not core). That keeps the
//! router unit-testable against fixtures. The config JSON schema is not
//! injected: it is [`crate::config_schema::published`], the document
//! `thegn config schema` prints.

use crate::help::registry::HelpRegistry;
use crate::help::search::{self, Ranker};
use crate::mcp::protocol::{JsonRpcRequest, JsonRpcResponse};
use crate::mcp::state::StateRouter;
use serde_json::{Value, json};
use std::fmt::Write as _;

/// A long-form document served as an MCP resource (README, CLI grammar, …).
/// `id` is the `thegn://doc/<id>` slug; `body` is markdown.
pub struct DocResource {
    pub id: String,
    pub title: String,
    pub body: String,
}

/// Resolve `explain_config`: given a dotted key, render the layer-resolution
/// trace (builtin → user file → profile → env/runtime). Injected by the host
/// so the config-file read (in `config_resolve::explain`) stays out of core.
/// There is no repo/workspace argument: that preference cascade has no
/// workspace layer, so a repo path would be accepted and silently ignored.
pub type ExplainFn<'a> = dyn Fn(&str) -> String + 'a;

/// Read-only docs/help/config MCP router. Borrows the registry + ranker for the
/// life of one `thegn mcp serve` process; owns the config/doc payloads.
pub struct DocsRouter<'a> {
    reg: &'a HelpRegistry,
    /// Resolved config as JSON, redacted by [`DocsRouter::new`].
    config: Value,
    /// Extra long-form docs exposed as `thegn://doc/<id>` resources.
    docs: Vec<DocResource>,
    ranker: &'a Ranker,
    explain: Box<ExplainFn<'a>>,
    /// Optional live-state tools ([`crate::mcp::state`]), merged into the same
    /// `tools/list` / `tools/call` surface. Composed here (not host-side) so
    /// the one router keeps owning the JSON-RPC envelope; the state router is
    /// itself pure — its data fetch is an injected closure.
    state: Option<StateRouter<'a>>,
}

impl<'a> DocsRouter<'a> {
    /// `config` may carry secrets: it is masked before the router stores it.
    /// `explain` must return text that is already masked.
    pub fn new(
        reg: &'a HelpRegistry,
        mut config: Value,
        docs: Vec<DocResource>,
        ranker: &'a Ranker,
        explain: impl Fn(&str) -> String + 'a,
    ) -> Self {
        redact(&mut config);
        Self {
            reg,
            config,
            docs,
            ranker,
            explain: Box::new(explain),
            state: None,
        }
    }

    /// Attach the live-state tool router (see [`crate::mcp::state`]).
    #[must_use]
    pub fn with_state(mut self, state: StateRouter<'a>) -> Self {
        self.state = Some(state);
        self
    }

    /// Handle one JSON-RPC request and return the response value.
    pub fn handle(&self, req_raw: &Value) -> Value {
        let valid_envelope = req_raw.as_object().is_some_and(|object| {
            object.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
                && object.get("method").is_some_and(Value::is_string)
                && object
                    .get("id")
                    .is_none_or(|id| id.is_null() || id.is_string() || id.is_number())
                && object
                    .get("params")
                    .is_none_or(|params| params.is_object() || params.is_array())
        });
        if !valid_envelope {
            let id = req_raw
                .get("id")
                .filter(|id| id.is_null() || id.is_string() || id.is_number())
                .cloned()
                .unwrap_or(Value::Null);
            return serde_json::to_value(JsonRpcResponse::error(
                id,
                -32600,
                "Invalid Request: invalid JSON-RPC request envelope",
            ))
            .unwrap();
        }
        let req: JsonRpcRequest = match serde_json::from_value(req_raw.clone()) {
            Ok(r) => r,
            Err(e) => {
                // The text already parsed as JSON (the host reports real parse
                // failures); a value that is not a request object is an
                // Invalid Request (-32600). Echo a well-formed id so the
                // client can correlate the error.
                let id = req_raw
                    .get("id")
                    .filter(|id| id.is_string() || id.is_number())
                    .cloned()
                    .unwrap_or(Value::Null);
                return serde_json::to_value(JsonRpcResponse::error(
                    id,
                    -32600,
                    &format!("Invalid Request: {e}"),
                ))
                .unwrap();
            }
        };
        let id = req.id.clone().unwrap_or(Value::Null);
        let result = match req.method.as_str() {
            "initialize" => Ok(self.initialize()),
            // MCP base protocol: a receiver MUST answer `ping` with an empty
            // result, or clients treat the server as dead.
            "ping" => Ok(json!({})),
            "tools/list" => Ok(self.tools_list()),
            "tools/call" => self.tools_call(&req.params),
            "resources/list" => Ok(self.resources_list()),
            "resources/read" => self.resources_read(&req.params),
            _ => Err((-32601, "Method not found".to_string())),
        };
        match result {
            Ok(res) => serde_json::to_value(JsonRpcResponse::success(id, res)).unwrap(),
            Err((code, msg)) => {
                serde_json::to_value(JsonRpcResponse::error(id, code, &msg)).unwrap()
            }
        }
    }

    fn initialize(&self) -> Value {
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {}, "resources": {} },
            "serverInfo": { "name": "thegn-docs", "version": env!("CARGO_PKG_VERSION") },
        })
    }

    fn tools_list(&self) -> Value {
        let mut list = self.docs_tools();
        if let Some(state) = &self.state {
            list.extend(state.tool_entries());
        }
        json!({ "tools": list })
    }

    fn docs_tools(&self) -> Vec<Value> {
        let tools = json!([
            {
                "name": "search_docs",
                "description": "Full-text search thegn's help corpus (how to use thegn: worktrees, sidebar, merge queue, sandboxing, keybindings, …). Returns matching page ids to read with read_doc.",
                "annotations": { "readOnlyHint": true, "destructiveHint": false },
                "inputSchema": { "type": "object",
                    "properties": { "query": { "type": "string", "description": "Search terms" } },
                    "required": ["query"] },
            },
            {
                "name": "read_doc",
                "description": "Read a help page's full markdown by id (from list_docs or search_docs). Includes the generated `keybindings` (effective keymap) and `config-reference` (every config key) pages.",
                "annotations": { "readOnlyHint": true, "destructiveHint": false },
                "inputSchema": { "type": "object",
                    "properties": { "id": { "type": "string", "description": "Page id, e.g. 'getting-started', 'merge-queue', 'keybindings'" } },
                    "required": ["id"] },
            },
            {
                "name": "list_docs",
                "description": "List every help page (id + title) — the browse index for thegn's documentation.",
                "annotations": { "readOnlyHint": true, "destructiveHint": false },
                "inputSchema": { "type": "object", "properties": {} },
            },
            {
                "name": "get_config",
                "description": "The user's current effective thegn config as JSON (secrets redacted). Pass a dotted `key` for one value, or omit for the whole tree.",
                "annotations": { "readOnlyHint": true, "destructiveHint": false },
                "inputSchema": { "type": "object",
                    "properties": { "key": { "type": "string", "description": "Dotted key, e.g. 'sandbox.backend' (optional)" } } },
            },
            {
                "name": "explain_config",
                "description": "Explain how a config key resolves: its effective value and which layer (builtin/user/profile/runtime) set it, with the value at each layer.",
                "annotations": { "readOnlyHint": true, "destructiveHint": false },
                "inputSchema": { "type": "object",
                    "properties": {
                        "key": { "type": "string", "description": "Dotted key, e.g. 'sandbox.backend'" } },
                    "required": ["key"] },
            },
        ]);
        tools.as_array().cloned().unwrap_or_default()
    }

    fn tools_call(&self, params: &Value) -> Result<Value, (i32, String)> {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params.get("arguments").cloned().unwrap_or(Value::Null);
        let str_arg = |k: &str| args.get(k).and_then(Value::as_str);
        match name {
            "search_docs" => {
                let query = str_arg("query").unwrap_or("");
                Ok(text_result(self.search_docs(query)))
            }
            "read_doc" => {
                let id = str_arg("id").unwrap_or("");
                match self.reg.page(id) {
                    Some(p) => Ok(text_result(p.body.clone())),
                    None => Err((-32602, format!("no such doc `{id}` (see list_docs)"))),
                }
            }
            "list_docs" => Ok(text_result(self.list_docs())),
            "get_config" => match str_arg("key") {
                Some(key) => match dotted_get(&self.config, key) {
                    Some(v) => Ok(text_result(pretty(v))),
                    None => Err((-32602, format!("no such config key `{key}`"))),
                },
                None => Ok(text_result(pretty(&self.config))),
            },
            "explain_config" => {
                let Some(key) = str_arg("key") else {
                    return Err((-32602, "missing `key`".to_string()));
                };
                Ok(text_result((self.explain)(key)))
            }
            _ => {
                // Not a docs tool — a state tool (when composed), else unknown.
                if let Some(state) = &self.state
                    && let Some(res) = state.call(name, &args)
                {
                    return res;
                }
                Err((-32601, format!("Tool not found: {name}")))
            }
        }
    }

    /// Render search hits as `id — title` lines with the matched snippet's
    /// section, so the agent can pick a page to `read_doc`.
    fn search_docs(&self, query: &str) -> String {
        let hits = search::search(self.reg.pages(), query, self.ranker);
        if hits.is_empty() {
            return format!("no help pages match {query:?}");
        }
        let mut out = String::new();
        for h in hits.iter().take(20) {
            write!(out, "{} — {}", h.page, h.title).expect("writing to String cannot fail");
            if let Some(s) = &h.snippet
                && let Some(sec) = &s.section
            {
                write!(out, "  [{sec}]").expect("writing to String cannot fail");
            }
            out.push('\n');
        }
        out
    }

    fn list_docs(&self) -> String {
        let mut out = String::new();
        for p in self.reg.pages() {
            let tag = if p.meta.generated { " (generated)" } else { "" };
            writeln!(out, "{} — {}{}", p.meta.id, p.meta.title, tag)
                .expect("writing to String cannot fail");
        }
        out
    }

    fn resources_list(&self) -> Value {
        let mut resources: Vec<Value> = self
            .reg
            .pages()
            .iter()
            .map(|p| {
                json!({
                    "uri": format!("thegn://help/{}", p.meta.id),
                    "name": p.meta.title,
                    "mimeType": "text/markdown",
                })
            })
            .collect();
        resources.push(json!({
            "uri": "thegn://config/current",
            "name": "Current config (redacted)",
            "mimeType": "application/json",
        }));
        resources.push(json!({
            "uri": "thegn://config/schema",
            "name": "Config JSON schema",
            "mimeType": "application/json",
        }));
        for d in &self.docs {
            resources.push(json!({
                "uri": format!("thegn://doc/{}", d.id),
                "name": d.title,
                "mimeType": "text/markdown",
            }));
        }
        json!({ "resources": resources })
    }

    fn resources_read(&self, params: &Value) -> Result<Value, (i32, String)> {
        let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
        let content = |mime: &str, text: String| {
            Ok(json!({ "contents": [{ "uri": uri, "mimeType": mime, "text": text }] }))
        };
        if let Some(id) = uri.strip_prefix("thegn://help/") {
            match self.reg.page(id) {
                Some(p) => content("text/markdown", p.body.clone()),
                None => Err((-32602, format!("Resource not found: {uri}"))),
            }
        } else if uri == "thegn://config/current" {
            content("application/json", pretty(&self.config))
        } else if uri == "thegn://config/schema" {
            content(
                "application/json",
                pretty(&crate::config_schema::published()),
            )
        } else if let Some(id) = uri.strip_prefix("thegn://doc/") {
            match self.docs.iter().find(|d| d.id == id) {
                Some(d) => content("text/markdown", d.body.clone()),
                None => Err((-32602, format!("Resource not found: {uri}"))),
            }
        } else {
            Err((-32602, format!("Resource not found: {uri}")))
        }
    }
}

/// Wrap `text` in the MCP `tools/call` content envelope. Shared with the
/// state router ([`crate::mcp::state`]) so both tool families answer in the
/// same shape.
pub(crate) fn text_result(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }] })
}

pub(crate) fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
}

/// Navigate a JSON object tree by a dotted key (`a.b.c`). Returns `None` if any
/// segment is missing or a non-object is traversed.
fn dotted_get<'v>(root: &'v Value, key: &str) -> Option<&'v Value> {
    let mut cur = root;
    for seg in key.split('.') {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

/// Mask secret scalar values in a resolved-config JSON tree in place, so the
/// docs endpoint can serve `get_config` / `thegn://config/current` without
/// leaking tokens or credentials.
///
/// This is a thin re-export of the canonical [`crate::redact::redact_json`]
/// seam — the sensitive-key list and predicate live there so every leak
/// surface (docs, crash reporter, doctor) shares one answer.
/// [`DocsRouter::new`] applies it to every config it is given.
pub fn redact(v: &mut Value) {
    crate::redact::redact_json(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::help::registry::HelpRegistry;

    /// Trivial substring ranker (mirrors search.rs's test ranker).
    fn ranker(needle: &str, haystacks: &[&str]) -> Vec<(usize, u16)> {
        let n = needle.to_ascii_lowercase();
        haystacks
            .iter()
            .enumerate()
            .filter(|(_, h)| h.to_ascii_lowercase().contains(&n))
            .map(|(i, _)| (i, 10))
            .collect()
    }

    fn registry() -> HelpRegistry {
        let index = "---\nid: index\ntitle: Welcome\n---\n# Tour\nthegn is a worktree IDE.\n";
        let mq =
            "---\nid: merge-queue\ntitle: Merge queue\n---\n# Draining\nrun the drain command\n";
        let (reg, errors) = HelpRegistry::build(&[index, mq], &[]);
        assert!(errors.is_empty(), "{errors:?}");
        reg
    }

    fn router<'a>(reg: &'a HelpRegistry, config: Value) -> DocsRouter<'a> {
        DocsRouter::new(
            reg,
            config,
            vec![DocResource {
                id: "cli".to_string(),
                title: "CLI".to_string(),
                body: "# CLI\ngrammar".to_string(),
            }],
            &ranker,
            |key| format!("{key} = <value> (from user)"),
        )
    }

    fn call(r: &DocsRouter, name: &str, args: Value) -> Value {
        let req = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": args } });
        r.handle(&req)
    }

    fn call_text(r: &DocsRouter, name: &str, args: Value) -> String {
        let resp = call(r, name, args);
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn initialize_reports_docs_server() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let resp = r.handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }));
        assert_eq!(resp["result"]["serverInfo"]["name"], "thegn-docs");
    }

    #[test]
    fn mcp_unknown_tool_error() {
        let reg = registry();
        let r =
            router(&reg, json!({})).with_state(StateRouter::new(vec![], |_, _| Ok(json!(null))));
        let response = call(&r, "not_a_tool", json!({}));
        assert_eq!(response["error"]["code"], -32601);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not_a_tool")
        );
    }

    #[test]
    fn tools_list_advertises_the_read_only_set() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let resp = r.handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }));
        let names: Vec<&str> = resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "search_docs",
                "read_doc",
                "list_docs",
                "get_config",
                "explain_config"
            ]
        );
    }

    #[test]
    fn search_docs_finds_a_page() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let out = call_text(&r, "search_docs", json!({ "query": "merge" }));
        assert!(out.contains("merge-queue — Merge queue"), "{out}");
    }

    #[test]
    fn search_docs_body_hit_reports_section() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let out = call_text(&r, "search_docs", json!({ "query": "drain command" }));
        assert!(out.contains("merge-queue"), "{out}");
        assert!(out.contains("[Draining]"), "section annotated: {out}");
    }

    #[test]
    fn read_doc_returns_body_and_errors_on_miss() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let out = call_text(&r, "read_doc", json!({ "id": "index" }));
        assert!(out.contains("thegn is a worktree IDE."), "{out}");
        let miss = call(&r, "read_doc", json!({ "id": "nope" }));
        assert_eq!(miss["error"]["code"], -32602);
    }

    #[test]
    fn list_docs_lists_every_page() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let out = call_text(&r, "list_docs", json!({}));
        assert!(out.contains("index — Welcome"), "{out}");
        assert!(out.contains("merge-queue — Merge queue"), "{out}");
    }

    #[test]
    fn get_config_whole_and_dotted() {
        let reg = registry();
        let cfg = json!({ "sandbox": { "backend": "podman" } });
        let r = router(&reg, cfg);
        let whole = call_text(&r, "get_config", json!({}));
        assert!(whole.contains("podman"), "{whole}");
        let one = call_text(&r, "get_config", json!({ "key": "sandbox.backend" }));
        assert_eq!(one.trim(), "\"podman\"");
        let miss = call(&r, "get_config", json!({ "key": "sandbox.nope" }));
        assert_eq!(miss["error"]["code"], -32602);
    }

    /// The router masks the config it is given: no read path can answer with a
    /// value the caller forgot to redact.
    #[test]
    fn config_read_paths_never_serve_a_secret() {
        const SENTINEL: &str = "mcp-secret-sentinel-4f2";
        let reg = registry();
        let r = router(
            &reg,
            json!({ "issues": { "linear": { "api_key": SENTINEL, "team": "ENG" } } }),
        );
        let whole = call(&r, "get_config", json!({}));
        let table = call(&r, "get_config", json!({ "key": "issues.linear" }));
        let leaf = call(&r, "get_config", json!({ "key": "issues.linear.api_key" }));
        let miss = call(
            &r,
            "get_config",
            json!({ "key": "issues.linear.api_key.x" }),
        );
        let resource = r.handle(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/read",
            "params": { "uri": "thegn://config/current" } }),
        );
        for response in [&whole, &table, &leaf, &miss, &resource] {
            assert!(!response.to_string().contains(SENTINEL), "{response}");
        }
        assert!(table.to_string().contains("ENG"), "{table}");
        assert!(
            leaf.to_string().contains(crate::redact::PLACEHOLDER),
            "{leaf}"
        );
        assert_eq!(miss["error"]["code"], -32602, "{miss}");
    }

    #[test]
    fn schema_resource_is_the_published_schema() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let response = r.handle(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/read",
            "params": { "uri": "thegn://config/schema" } }),
        );
        let text = response["result"]["contents"][0]["text"].as_str().unwrap();
        let served: Value = serde_json::from_str(text).unwrap();
        // Not `assert_eq!`: a failure would print both half-megabyte documents.
        assert!(
            served == crate::config_schema::published(),
            "thegn://config/schema differs from `thegn config schema`"
        );
    }

    #[test]
    fn explain_config_uses_injected_closure() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let out = call_text(&r, "explain_config", json!({ "key": "sandbox.backend" }));
        assert!(
            out.contains("sandbox.backend = <value> (from user)"),
            "{out}"
        );
    }

    /// Regression (THE-3392): `explain_config` once forwarded an unadvertised
    /// `repo` argument that the host discarded. The schema must advertise
    /// exactly what the tool honours, and must not claim a workspace layer.
    #[test]
    fn explain_config_schema_advertises_only_honoured_arguments() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let resp = r.handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }));
        let tool = resp["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .find(|t| t["name"] == "explain_config")
            .expect("explain_config listed");
        let props = tool["inputSchema"]["properties"]
            .as_object()
            .expect("properties object");
        let keys: Vec<&str> = props.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["key"]);
        let desc = tool["description"].as_str().unwrap_or("");
        assert!(!desc.contains("workspace"), "{desc}");
    }

    #[test]
    fn ping_answers_an_empty_result() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let resp = r.handle(&json!({ "jsonrpc": "2.0", "id": 7, "method": "ping" }));
        assert_eq!(resp["id"], 7);
        assert!(resp.get("error").is_none(), "{resp}");
        assert_eq!(resp["result"], json!({}));
    }

    #[test]
    fn a_non_request_object_is_an_invalid_request_not_a_parse_error() {
        let reg = registry();
        let r = router(&reg, json!({}));
        // Valid JSON, but no `method`: Invalid Request, with the id echoed.
        let resp = r.handle(&json!({ "jsonrpc": "2.0", "id": 9 }));
        assert_eq!(resp["error"]["code"], -32600, "{resp}");
        assert_eq!(resp["id"], 9);
        // A structured id is not echoed.
        let resp = r.handle(&json!({ "jsonrpc": "2.0", "id": {"x": 1}, "method": 3 }));
        assert_eq!(resp["error"]["code"], -32600, "{resp}");
        assert_eq!(resp["id"], Value::Null);
    }

    #[test]
    fn invalid_jsonrpc_version_and_structured_id_are_invalid_requests() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let wrong_version = r.handle(&json!({ "jsonrpc": "1.0", "id": 7, "method": "ping" }));
        assert_eq!(wrong_version["error"]["code"], -32600, "{wrong_version}");
        assert_eq!(wrong_version["id"], 7);

        let structured_id = r.handle(&json!({ "jsonrpc": "2.0", "id": {}, "method": "ping" }));
        assert_eq!(structured_id["error"]["code"], -32600, "{structured_id}");
        assert_eq!(structured_id["id"], Value::Null);
    }

    #[test]
    fn unknown_method_and_tool_error() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let m = r.handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "nope" }));
        assert_eq!(m["error"]["code"], -32601);
        let t = call(&r, "no_such_tool", json!({}));
        assert_eq!(t["error"]["code"], -32601);
    }

    #[test]
    fn resources_round_trip() {
        let reg = registry();
        let r = router(&reg, json!({ "a": 1 }));
        let list = r.handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/list" }));
        let uris: Vec<String> = list["result"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|res| res["uri"].as_str().unwrap().to_string())
            .collect();
        assert!(uris.contains(&"thegn://help/index".to_string()));
        assert!(uris.contains(&"thegn://config/current".to_string()));
        assert!(uris.contains(&"thegn://config/schema".to_string()));
        assert!(uris.contains(&"thegn://doc/cli".to_string()));

        let read = |uri: &str| {
            r.handle(
                &json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/read",
                "params": { "uri": uri } }),
            )
        };
        let help = read("thegn://help/index");
        assert!(
            help["result"]["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("worktree IDE")
        );
        let doc = read("thegn://doc/cli");
        assert!(
            doc["result"]["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("grammar")
        );
        let bad = read("thegn://help/missing");
        assert_eq!(bad["error"]["code"], -32602);
    }

    #[test]
    fn state_router_composes_into_tools_list_and_call() {
        use crate::mcp::state::StateRouter;
        let reg = registry();
        let r = router(&reg, json!({})).with_state(StateRouter::new(vec!["me"], |cap, _| {
            Ok(json!({"cap": cap}))
        }));
        let resp = r.handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }));
        let names: Vec<&str> = resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"search_docs"), "{names:?}");
        assert!(names.contains(&"me"), "{names:?}");
        // Not allowed → not advertised…
        assert!(!names.contains(&"sessions_list"), "{names:?}");
        // …but a call for it still explains the missing scope.
        let denied = call(&r, "sessions_list", json!({}));
        assert_eq!(denied["error"]["code"], -32001);
        // Allowed state calls route through the injected fetch.
        let out = call_text(&r, "me", json!({}));
        assert!(out.contains("\"cap\": \"me\""), "{out}");
    }

    #[test]
    fn redact_masks_secrets_and_keeps_the_rest() {
        let mut v = json!({
            "github_token": "ghp_realsecret",
            "sandbox": { "backend": "podman" },
            "accounts": [ { "name": "work", "api_key": "sk-123" } ],
            "monitor_key": "F5",
            "keybinds": { "quit": "ctrl-q" },
        });
        redact(&mut v);
        assert_eq!(v["github_token"], "***redacted***");
        assert_eq!(v["accounts"][0]["api_key"], "***redacted***");
        assert_eq!(v["monitor_key"], "***redacted***"); // ends_with _key
        // Non-secrets survive, including the name alongside a redacted key.
        assert_eq!(v["sandbox"]["backend"], "podman");
        assert_eq!(v["accounts"][0]["name"], "work");
        assert_eq!(v["keybinds"]["quit"], "ctrl-q");
    }

    #[test]
    fn docs_tools_are_annotated_read_only() {
        let reg = registry();
        let r = router(&reg, json!({}));
        let resp = r.handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }));
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 5);
        for tool in tools {
            assert_eq!(tool["annotations"]["readOnlyHint"], json!(true));
            assert_eq!(tool["annotations"]["destructiveHint"], json!(false));
        }
    }
}
