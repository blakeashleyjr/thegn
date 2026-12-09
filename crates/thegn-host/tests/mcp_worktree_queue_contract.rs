//! THE-2985: the stdio MCP server exposes the documented worktree and queue
//! tools, routes them against a disposable repository, and enforces scopes.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use thegn_core::config::DaemonConfig;

const WORKTREE_QUEUE_TOOLS: &[(&str, &str)] = &[
    ("worktrees_list", "read"),
    ("worktrees_sandbox_profile", "read"),
    ("worktrees_open", "write"),
    ("worktrees_create", "git"),
    ("merge_list", "read"),
    ("merge_add", "git"),
    ("merge_drain", "git"),
];

struct Fixture {
    root: tempfile::TempDir,
    repo: PathBuf,
    runtime: PathBuf,
    socket: PathBuf,
}

impl Fixture {
    fn new(scopes: &str) -> Self {
        let root = tempfile::Builder::new()
            .prefix("tg-mcp-worktree-queue-")
            .tempdir_in("/tmp")
            .expect("create isolated MCP fixture");
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).expect("create fixture repository");
        let runtime = root.path().join("runtime");
        std::fs::create_dir(&runtime).expect("create fixture runtime directory");
        let state_home = root.path().join("state");
        let config_home = root.path().join("config");
        for dir in [&state_home, &config_home] {
            std::fs::create_dir_all(dir).expect("create isolated XDG directory");
        }
        let config_dir = config_home.join("thegn");
        std::fs::create_dir_all(&config_dir).expect("create thegn config directory");
        let worktrees_dir = root.path().join("worktrees");
        std::fs::write(
            config_dir.join("config.toml"),
            format!(
                "worktrees_dir = {:?}\n\n[mcp.serve]\nscopes = {:?}\n\n[merge_queue]\nenabled = true\ntarget_branch = \"main\"\ngate_on = true\ngate_command = \"true\"\n",
                worktrees_dir,
                scopes.split(',').collect::<Vec<_>>()
            ),
        )
        .expect("write isolated MCP scope ceiling");

        let runtime_str = runtime.to_str().expect("runtime path is UTF-8");
        let socket =
            DaemonConfig::default().socket_path(Some(runtime_str), &state_home.join("thegn"));
        let fixture = Self {
            root,
            repo,
            runtime,
            socket,
        };
        fixture.init_repo();
        fixture
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .env_clear()
            .current_dir(&self.repo)
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("XDG_CACHE_HOME", self.root.path().join("cache"))
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("TMPDIR", self.root.path())
            .env("THEGN_CHANNEL", "dev")
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        command
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "fixture initializes an isolated Git repository"
    )]
    fn init_repo(&self) {
        let init = thegn_core::util::git_cmd(&self.repo)
            .args(["init", "--quiet", "--initial-branch=main"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("run fixture git init");
        assert!(
            init.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        // The merge drain under test commits with the ambient environment, so
        // the identity must live in the fixture repo: machines without a
        // global git identity (fresh build VMs) must still pass.
        for (key, value) in [
            ("user.name", "Thegn Test"),
            ("user.email", "test@example.invalid"),
        ] {
            let set = thegn_core::util::git_cmd(&self.repo)
                .args(["config", key, value])
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("set fixture identity");
            assert!(set.status.success(), "git config {key} failed");
        }
        let commit = thegn_core::util::git_cmd(&self.repo)
            .args([
                "-c",
                "user.name=Thegn Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "--quiet",
                "-m",
                "fixture base",
            ])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("create fixture commit");
        assert!(
            commit.status.success(),
            "fixture commit failed: {}",
            String::from_utf8_lossy(&commit.stderr)
        );
        let branch = thegn_core::util::git_cmd(&self.repo)
            .args(["switch", "--quiet", "-c", "fixture-branch"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("create fixture branch");
        assert!(
            branch.status.success(),
            "fixture branch failed: {}",
            String::from_utf8_lossy(&branch.stderr)
        );
        let feature_commit = thegn_core::util::git_cmd(&self.repo)
            .args([
                "-c",
                "user.name=Thegn Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "--quiet",
                "-m",
                "fixture feature",
            ])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("create fixture feature commit");
        assert!(
            feature_commit.status.success(),
            "fixture feature commit failed: {}",
            String::from_utf8_lossy(&feature_commit.stderr)
        );
    }

    fn start_daemon(&self) -> Daemon {
        let child = self
            .command()
            .args(["daemon"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start isolated daemon");
        let mut daemon = Daemon(child);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.socket.exists() && Instant::now() < deadline {
            if let Some(status) = daemon.0.try_wait().expect("poll isolated daemon") {
                panic!("isolated daemon exited before binding its socket: {status}");
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            self.socket.exists(),
            "isolated daemon did not bind its socket"
        );
        daemon
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "fixture owns and reaps its MCP child"
    )]
    fn mcp(&self, scopes: &str, requests: &[Value]) -> Vec<Value> {
        let mut child = self
            .command()
            .args(["mcp", "serve", "--scopes", scopes])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start isolated MCP stdio server");
        {
            let mut stdin = child.stdin.take().expect("MCP stdin");
            for request in requests {
                writeln!(stdin, "{request}").expect("write MCP request");
            }
        }
        let output = child.wait_with_output().expect("wait for MCP stdio server");
        assert!(output.status.success(), "MCP server exited unsuccessfully");
        String::from_utf8(output.stdout)
            .expect("MCP stdout is UTF-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("MCP emits JSON-RPC responses"))
            .collect()
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    #[expect(
        clippy::disallowed_methods,
        reason = "fixture owns and reaps its daemon"
    )]
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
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

fn response(responses: &[Value], id: u64) -> &Value {
    responses
        .iter()
        .find(|value| value["id"] == id)
        .unwrap_or_else(|| panic!("missing MCP response {id}: {responses:?}"))
}

fn tool_json(response: &Value) -> Value {
    assert!(
        response.get("error").is_none(),
        "MCP call failed: {response}"
    );
    let body = response["result"]["content"][0]["text"]
        .as_str()
        .expect("state tool returns JSON text");
    serde_json::from_str(body).expect("state tool text is JSON")
}

fn fixture_worktree_path(response: &Value) -> String {
    tool_json(response)["path"]
        .as_str()
        .expect("worktrees_create returns the created worktree path")
        .to_string()
}

fn documented_tool_names() -> Vec<&'static str> {
    WORKTREE_QUEUE_TOOLS.iter().map(|(name, _)| *name).collect()
}

fn documented_table_tool_names(docs: &str) -> Vec<String> {
    let section = docs
        .split("### Worktrees and merge queue\n")
        .nth(1)
        .expect("worktree and queue tool table exists")
        .split("\n### ")
        .next()
        .expect("worktree and queue tool section is bounded");
    section
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("| `")
                .and_then(|row| row.split_once('`'))
                .map(|(name, _)| name.to_string())
        })
        .collect()
}

fn documented_table_tool_scopes(docs: &str) -> Vec<(String, String)> {
    let section = docs
        .split("### Worktrees and merge queue\n")
        .nth(1)
        .expect("worktree and queue tool table exists")
        .split("\n### ")
        .next()
        .expect("worktree and queue tool section is bounded");
    section
        .lines()
        .filter_map(|line| {
            let mut columns = line.split('|');
            let name = columns
                .nth(1)?
                .trim()
                .strip_prefix('`')?
                .strip_suffix('`')?;
            let scope = columns
                .next()?
                .trim()
                .strip_prefix('`')?
                .strip_suffix('`')?;
            Some((name.to_string(), scope.to_string()))
        })
        .collect()
}

fn tool_names(response: &Value) -> Vec<String> {
    response["result"]["tools"]
        .as_array()
        .expect("tools/list returns a tools array")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .map(str::to_string)
        .collect()
}

#[test]
fn stdio_mcp_worktree_and_queue_contract_matches_docs_and_enforces_scopes() {
    if !thegn_core::testenv::require_or_skip("Unix-socket MCP daemon", cfg!(unix)) {
        return;
    }

    let fixture = Fixture::new("read,write,git");
    let _daemon = fixture.start_daemon();
    let repo = fixture.repo.to_string_lossy().into_owned();
    let requests = [
        rpc(
            1,
            "initialize",
            json!({
                "protocolVersion":"2024-11-05",
                "capabilities":{},
                "clientInfo":{"name":"the2985-contract","version":"1"}
            }),
        ),
        json!({"jsonrpc":"2.0", "method":"notifications/initialized", "params":{}}),
        rpc(2, "tools/list", json!({})),
        call(
            3,
            "worktrees_create",
            json!({"repo":repo, "branch":"mcp-contract"}),
        ),
    ];
    let first = fixture.mcp("read,write,git", &requests);
    assert_eq!(
        response(&first, 1)["result"]["protocolVersion"],
        "2024-11-05"
    );

    let created_path = fixture_worktree_path(response(&first, 3));
    let registered = fixture.mcp(
        "read,write,git",
        &[
            rpc(20, "initialize", json!({"protocolVersion":"2024-11-05", "capabilities":{}, "clientInfo":{"name":"the2985-contract","version":"1"}})),
            json!({"jsonrpc":"2.0", "method":"notifications/initialized", "params":{}}),
            call(22, "worktrees_list", json!({})),
            call(23, "worktrees_open", json!({"repo":created_path})),
        ],
    );
    let listed_worktrees = tool_json(response(&registered, 22));
    assert!(
        listed_worktrees["worktrees"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["path"] == created_path)),
        "worktrees_list returns the registered fixture worktree"
    );
    assert!(
        response(&registered, 23)["error"].is_null(),
        "worktrees_open accepts a focus intent"
    );
    let intent_db = thegn_core::db::Db::open_at(&fixture.root.path().join("state/thegn/thegn.db"))
        .expect("open fixture database to inspect focus intent");
    let intents = thegn_core::store::IntentStore::take_intents(&intent_db, "focus_workspace")
        .expect("read queued focus intent");
    let focus: thegn_core::models::FocusIntent = serde_json::from_str(
        &intents
            .last()
            .expect("worktrees_open queues a focus intent")
            .payload,
    )
    .expect("focus intent payload is valid");
    assert_eq!(focus.repo, created_path);

    let listed = tool_names(response(&first, 2));
    let mut advertised: Vec<&str> = WORKTREE_QUEUE_TOOLS
        .iter()
        .filter_map(|(name, _)| {
            listed
                .iter()
                .any(|listed_name| listed_name.as_str() == *name)
                .then_some(*name)
        })
        .collect();
    let mut actual_family: Vec<String> = listed
        .iter()
        .filter(|name| name.starts_with("worktrees_") || name.starts_with("merge_"))
        .cloned()
        .collect();
    let mut pinned = documented_tool_names();
    actual_family.sort();
    pinned.sort_unstable();
    advertised.sort_unstable();
    assert_eq!(advertised, pinned);
    assert_eq!(
        actual_family,
        pinned
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
    );
    let docs = include_str!("../../../docs/help/ai-usage.md");
    for scope in ["read", "write", "git"] {
        let scoped = fixture.mcp(
            scope,
            &[
                rpc(80, "initialize", json!({"protocolVersion":"2024-11-05", "capabilities":{}, "clientInfo":{"name":"the2985-contract","version":"1"}})),
                json!({"jsonrpc":"2.0", "method":"notifications/initialized", "params":{}}),
                rpc(81, "tools/list", json!({})),
            ],
        );
        let discovered = tool_names(response(&scoped, 81));
        for (name, required) in documented_table_tool_scopes(docs) {
            let expected = scope == required || (required == "read" && scope != "read");
            assert_eq!(
                discovered.iter().any(|listed| listed == &name),
                expected,
                "{name} discovery matches its documented {required} scope under --scopes {scope}"
            );
        }
    }
    let mut documented = documented_table_tool_names(docs);
    documented.sort();
    assert_eq!(
        documented, actual_family,
        "documented MCP tools match tools/list"
    );
    assert_eq!(
        documented_table_tool_scopes(docs)
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        documented_tool_names().into_iter().collect::<Vec<_>>(),
        "docs table covers the pinned contract tool list"
    );
    let later = fixture.mcp(
        "read,write,git",
        &[
            rpc(30, "initialize", json!({"protocolVersion":"2024-11-05", "capabilities":{}, "clientInfo":{"name":"the2985-contract","version":"1"}})),
            json!({"jsonrpc":"2.0", "method":"notifications/initialized", "params":{}}),
            call(
                5,
                "worktrees_sandbox_profile",
                json!({"worktree":created_path}),
            ),
            call(6, "merge_list", json!({"worktree":created_path})),
            call(7, "merge_add", json!({"worktree":created_path})),
            call(8, "merge_list", json!({"worktree":created_path})),
        ],
    );
    for id in [5, 6, 7, 8] {
        assert!(
            response(&later, id).get("error").is_none(),
            "{id}: {}",
            response(&later, id)
        );
    }
    let queued = tool_json(response(&later, 8));
    assert!(
        queued["queue"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["branch"] == "mcp-contract"
                    && row["target_branch"] == "main"
                    && row["status"] == "queued"
            })
        }),
        "merge_list includes the enqueued branch and explicit target: {queued}"
    );

    let drain = fixture.mcp(
        "read,write,git",
        &[
            rpc(40, "initialize", json!({"protocolVersion":"2024-11-05", "capabilities":{}, "clientInfo":{"name":"the2985-contract","version":"1"}})),
            json!({"jsonrpc":"2.0", "method":"notifications/initialized", "params":{}}),
            call(42, "merge_drain", json!({"worktree":created_path})),
        ],
    );
    let started = tool_json(response(&drain, 42));
    assert_eq!(started["started"], true);
    assert_eq!(started["repo"], repo);

    let mut drained = false;
    // Each status probe starts an owned CLI process and a fresh MCP daemon
    // connection; leave room for loaded CI workers while keeping the contract
    // bounded.
    for attempt in 0..120 {
        thread::sleep(Duration::from_secs(1));
        let check = fixture.mcp(
            "read,write,git",
            &[
                rpc(50, "initialize", json!({"protocolVersion":"2024-11-05", "capabilities":{}, "clientInfo":{"name":"the2985-contract","version":"1"}})),
                json!({"jsonrpc":"2.0", "method":"notifications/initialized", "params":{}}),
                call(52, "merge_list", json!({"worktree":created_path})),
            ],
        );
        let rows = tool_json(response(&check, 52));
        // The MCP contract is that `merge_drain` really drives the queue: the
        // row leaves `queued` for a terminal drain outcome. Whether the sealed
        // gate can then land depends on the host's sandbox runtime (an
        // unattended land needs a working OCI gate, THE-3073), so `landed` and
        // a reported gate outcome both satisfy the contract.
        if rows["queue"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["branch"] == "mcp-contract"
                    && matches!(
                        row["status"].as_str(),
                        Some("landed" | "gate_error" | "gate_failed")
                    )
            })
        }) {
            drained = true;
            break;
        }
        assert!(
            attempt < 119,
            "merge drain did not finish within two minutes; last queue rows: {}",
            rows["queue"]
        );
    }
    assert!(
        drained,
        "merge drain reached a terminal outcome within two minutes"
    );

    let restricted = Fixture::new("read");
    let _restricted_daemon = restricted.start_daemon();
    let restricted_repo = restricted.repo.to_string_lossy().into_owned();
    let denied_path = restricted
        .root
        .path()
        .join("worktrees/restricted-must-not-create");
    let denied = restricted.mcp(
        "read,write,git",
        &[
            rpc(70, "initialize", json!({"protocolVersion":"2024-11-05", "capabilities":{}, "clientInfo":{"name":"the2985-contract","version":"1"}})),
            json!({"jsonrpc":"2.0", "method":"notifications/initialized", "params":{}}),
            rpc(72, "tools/list", json!({})),
            call(73, "worktrees_create", json!({"repo":restricted_repo, "branch":"restricted-must-not-create"})),
            call(74, "merge_add", json!({"worktree":restricted_repo})),
            call(75, "merge_drain", json!({"worktree":restricted_repo})),
            call(76, "worktrees_open", json!({"repo":restricted_repo})),
        ],
    );
    let restricted_tools = tool_names(response(&denied, 72));
    for name in [
        "worktrees_open",
        "worktrees_create",
        "merge_add",
        "merge_drain",
    ] {
        assert!(
            !restricted_tools.iter().any(|listed| listed == name),
            "read-only ceiling excludes {name}"
        );
    }
    for id in [73, 74, 75, 76] {
        assert_eq!(response(&denied, id)["error"]["code"], -32001);
        let expected_scope = if id == 76 { "write" } else { "git" };
        assert!(
            response(&denied, id)["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(&format!("--scopes {expected_scope}"))),
            "denial explains the missing {expected_scope} scope: {}",
            response(&denied, id)
        );
    }
    assert!(
        !denied_path.exists(),
        "denied calls leave fixture state unchanged"
    );
    let state = restricted.mcp(
        "read",
        &[
            rpc(90, "initialize", json!({"protocolVersion":"2024-11-05", "capabilities":{}, "clientInfo":{"name":"the2985-contract","version":"1"}})),
            json!({"jsonrpc":"2.0", "method":"notifications/initialized", "params":{}}),
            call(91, "worktrees_list", json!({})),
            call(92, "merge_list", json!({"worktree":restricted_repo})),
        ],
    );
    assert!(
        tool_json(response(&state, 91))["worktrees"]
            .as_array()
            .is_some_and(Vec::is_empty)
    );
    assert!(
        tool_json(response(&state, 92))["queue"]
            .as_array()
            .is_some_and(Vec::is_empty)
    );
}
