//! One disposable, process-level acceptance of the Lead's native MCP boundary.
//!
//! This starts the real daemon and `thegn mcp serve`, but never starts an agent
//! or configures a provider. The approved rule is never given an event.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use thegn_core::config::DaemonConfig;
use thegn_core::store::NotificationStore;

struct Fixture {
    root: tempfile::TempDir,
    runtime: PathBuf,
    socket: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("tg2171")
            .tempdir_in("/tmp")
            .expect("create isolated Lead acceptance root");
        let runtime = root.path().join("runtime");
        std::fs::create_dir(&runtime).expect("create isolated runtime");
        let socket = DaemonConfig::default().socket_path(
            Some(runtime.to_str().expect("runtime path is UTF-8")),
            &root.path().join("state/thegn"),
        );
        Self {
            root,
            runtime,
            socket,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .env_clear()
            .current_dir(self.root.path())
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("XDG_CACHE_HOME", self.root.path().join("cache"))
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("APPDATA", self.root.path().join("AppData/Roaming"))
            .env("LOCALAPPDATA", self.root.path().join("AppData/Local"))
            .env("TMPDIR", self.root.path())
            .env("THEGN_CHANNEL", "dev")
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        command
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    #[expect(
        clippy::disallowed_methods,
        reason = "the fixture owns and reaps its daemon"
    )]
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the fixture owns and polls its daemon child"
)]
fn start_daemon(fixture: &Fixture) -> Daemon {
    let child = fixture
        .command()
        .args(["daemon"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start isolated native daemon");
    // Own the child before polling so a timeout or assertion also reaps it.
    let mut daemon = Daemon(child);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fixture.socket.exists() && Instant::now() < deadline {
        if let Some(status) = daemon.0.try_wait().expect("poll daemon") {
            panic!("isolated daemon exited before binding its socket: {status}");
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        fixture.socket.exists(),
        "daemon did not bind its isolated socket"
    );
    daemon
}

fn rpc(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
}

fn call(id: u64, name: &str, arguments: Value) -> Value {
    rpc(
        id,
        "tools/call",
        json!({"name":name, "arguments":arguments}),
    )
}

/// Run the real stdio MCP endpoint against a finite request stream.
#[expect(
    clippy::disallowed_methods,
    reason = "the fixture owns and reaps its MCP child"
)]
fn mcp(fixture: &Fixture, requests: &[Value]) -> Vec<Value> {
    let mut child = fixture
        .command()
        .args(["mcp", "serve", "--scopes", "read,write"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start native MCP stdio server");
    {
        let mut stdin = child.stdin.take().expect("MCP stdin");
        for request in requests {
            writeln!(stdin, "{request}").expect("write MCP request");
        }
    }
    let output = child.wait_with_output().expect("wait for MCP server");
    assert!(output.status.success(), "MCP server exited unsuccessfully");
    String::from_utf8(output.stdout)
        .expect("MCP stdout is UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("MCP emits one JSON response per line"))
        .collect()
}

fn result<'a>(responses: &'a [Value], id: u64) -> &'a Value {
    responses
        .iter()
        .find(|response| response["id"] == id)
        .unwrap_or_else(|| panic!("missing MCP response {id}: {responses:?}"))
}

fn tool_json(response: &Value) -> Value {
    assert!(
        response.get("error").is_none(),
        "MCP call failed: {response}"
    );
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("state tool returns JSON text");
    serde_json::from_str(text).expect("state tool text is JSON")
}

fn run_cli(fixture: &Fixture, args: &[&str]) -> String {
    #[expect(
        clippy::disallowed_methods,
        reason = "the fixture owns its bounded CLI child"
    )]
    let output = fixture
        .command()
        .args(args)
        .output()
        .expect("run isolated operator CLI");
    assert!(
        output.status.success(),
        "thegn {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("CLI stdout is UTF-8")
}

#[test]
fn lead_native_mcp_acceptance_is_isolated_and_operator_boundaries_hold() {
    if !thegn_core::testenv::require_or_skip("Unix-socket native daemon", cfg!(unix)) {
        return;
    }

    let fixture = Fixture::new();
    let _daemon = start_daemon(&fixture);

    // A real, synthetic local row is the only row the write-scoped MCP client
    // may acknowledge. It has no relationship to the separate rule approval.
    let db_path = fixture.root.path().join("state/thegn/thegn.db");
    let db = thegn_core::db::Db::open_at(&db_path).expect("open isolated fixture DB");
    let notification_id = db
        .put_notification(
            "agent_done",
            "fixture:the2171",
            "synthetic disposable acceptance row",
            "",
        )
        .expect("insert fixture-owned notification");
    drop(db);

    let first = mcp(
        &fixture,
        &[
            rpc(
                1,
                "initialize",
                json!({"protocolVersion":"2024-11-05", "capabilities":{}, "clientInfo":{"name":"the2171-test","version":"1"}}),
            ),
            rpc(2, "tools/list", json!({})),
            call(3, "overview_get", json!({})),
            call(4, "notifications_list", json!({"unread":true})),
            call(
                5,
                "automations_put",
                json!({"rule":{
                    "name":"the2171-fixture",
                    "when":"issue_matched",
                    "autonomy":"merge",
                    "then":{"cap":"pipeline.start", "stage":"code", "agent":"fixture-no-agent"}
                }}),
            ),
            call(
                6,
                "approvals_list",
                json!({"issue_id":"rule:lead:the2171-fixture"}),
            ),
            call(7, "notifications_ack", json!({"id":notification_id})),
            call(
                8,
                "approvals_resolve",
                json!({
                    "issue_id":"rule:lead:the2171-fixture", "stage":"arm",
                    "commit_sha":"0000000000000000000000000000000000000000",
                    "decision":"approve", "approver":"fixture-operator"
                }),
            ),
            call(9, "automations_halt", json!({"keep_sessions":false})),
        ],
    );
    let overview = tool_json(result(&first, 3));
    assert!(overview["worktrees"].as_array().unwrap().is_empty());
    assert_eq!(overview["notifications"]["unread"], 1);
    let before = tool_json(result(&first, 4));
    assert_eq!(
        before["notifications"].as_array().unwrap().len(),
        1,
        "only the fixture row is visible"
    );
    let put = tool_json(result(&first, 5));
    assert_eq!(put["id"], "lead:the2171-fixture");
    assert_eq!(put["awaiting_approval"], true);
    let pending = tool_json(result(&first, 6));
    let approval = pending["pending"]
        .as_array()
        .and_then(|rows| rows.first())
        .expect("stored rule creates one server-owned approval request");
    assert_eq!(approval["issue_id"], "rule:lead:the2171-fixture");
    assert_eq!(approval["stage"], "arm");
    let sha = approval["commit_sha"]
        .as_str()
        .expect("server-chosen rule digest");
    assert_eq!(sha.len(), 40);
    assert!(sha.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let ack = tool_json(result(&first, 7));
    assert_eq!(ack["acked"], 1);
    assert!(
        result(&first, 8)["error"].is_object(),
        "Lead MCP resolved an operator approval"
    );
    assert!(
        result(&first, 9)["error"].is_object(),
        "Lead MCP invoked operator halt"
    );
    let tools = result(&first, 2)["result"]["tools"]
        .as_array()
        .expect("MCP tools list");
    assert!(!tools.iter().any(|tool| tool["name"] == "approvals_resolve"));
    assert!(!tools.iter().any(|tool| tool["name"] == "automations_halt"));

    // Resolve only the triple created by the daemon for this exact stored rule.
    let params = json!({
        "issue_id":approval["issue_id"], "stage":approval["stage"],
        "commit_sha":approval["commit_sha"], "decision":"approve",
        "approver":"fixture-operator"
    });
    let params_text = serde_json::to_string(&params).unwrap();
    run_cli(
        &fixture,
        &["api", "call", "approvals.resolve", "--params", &params_text],
    );

    let after = mcp(
        &fixture,
        &[
            call(1, "notifications_list", json!({"unread":true})),
            call(
                2,
                "approvals_list",
                json!({"issue_id":"rule:lead:the2171-fixture"}),
            ),
        ],
    );
    assert_eq!(
        tool_json(result(&after, 1))["notifications"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let resolved = tool_json(result(&after, 2));
    let record = resolved["approvals"]
        .as_array()
        .unwrap()
        .first()
        .expect("recorded approval");
    assert_eq!(record["issue_id"], approval["issue_id"]);
    assert_eq!(record["stage"], approval["stage"]);
    assert_eq!(record["commit_sha"], approval["commit_sha"]);
    assert_eq!(record["approver"], "fixture-operator");
    assert_eq!(record["state"], "live");

    let halt = run_cli(&fixture, &["lead", "pause"]);
    assert!(
        halt.contains("automations paused"),
        "operator halt did not report pause: {halt}"
    );
    let status = run_cli(&fixture, &["lead", "status", "--json"]);
    let status: Value = serde_json::from_str(&status).expect("Lead status is JSON");
    assert_eq!(status["paused"], true);
    assert!(
        halt.contains("no automation or Lead-opened sessions were running"),
        "halt targeted an unexpected session: {halt}"
    );
    let final_observation = mcp(
        &fixture,
        &[
            call(1, "overview_get", json!({})),
            call(2, "sessions_list", json!({})),
        ],
    );
    assert!(result(&final_observation, 1)["error"].is_null());
    let sessions = tool_json(result(&final_observation, 2));
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 0);
}
