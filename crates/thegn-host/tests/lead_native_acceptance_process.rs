//! Process-level acceptances of the Lead's native MCP boundary.
//!
//! One test starts the real daemon and MCP endpoint without an agent; the Linux
//! security test starts a disposable session to deliver a configured `lead.wake`
//! event through the production path.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::Read;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::process::ExitStatus;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use thegn_core::config::DaemonConfig;
use thegn_core::store::{NotificationStore, WorkspaceStore};

const PROCESS_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(any(target_os = "linux", target_os = "macos"))]
const OUTPUT_LIMIT: u64 = 64 * 1024;

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Captured {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

struct Fixture {
    root: tempfile::TempDir,
    runtime: PathBuf,
    _runtime_root: Option<tempfile::TempDir>,
    socket: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::build(false)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn new_outside_tmp() -> Self {
        Self::build(true)
    }

    fn build(outside_tmp: bool) -> Self {
        let root = tempfile::Builder::new()
            .prefix(".tg2171-")
            .tempdir_in(if outside_tmp {
                env!("CARGO_MANIFEST_DIR")
            } else {
                "/tmp"
            })
            .expect("create isolated Lead acceptance root");
        let runtime_root = outside_tmp.then(|| {
            tempfile::Builder::new()
                .prefix("tg2171-runtime-")
                .tempdir_in("/tmp")
                .expect("create short isolated daemon runtime")
        });
        let runtime = runtime_root.as_ref().map_or_else(
            || root.path().join("runtime"),
            |dir| dir.path().to_path_buf(),
        );
        if runtime_root.is_none() {
            std::fs::create_dir(&runtime).expect("create isolated runtime");
        }
        let socket = DaemonConfig::default().socket_path(
            Some(runtime.to_str().expect("runtime path is UTF-8")),
            &root.path().join("state/thegn"),
        );
        Self {
            root,
            runtime,
            _runtime_root: runtime_root,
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

fn result(responses: &[Value], id: u64) -> &Value {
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[expect(
    clippy::disallowed_methods,
    reason = "process test bounds captured children and reaps them on timeout"
)]
fn run_bounded(command: &mut Command, capture_dir: &std::path::Path, label: &str) -> Captured {
    let stdout_path = capture_dir.join(format!("{label}.stdout"));
    let stderr_path = capture_dir.join(format!("{label}.stderr"));
    let stdout = std::fs::File::create(&stdout_path).expect("create bounded stdout capture");
    let stderr = std::fs::File::create(&stderr_path).expect("create bounded stderr capture");
    let mut child = command
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("spawn bounded process");
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        for path in [&stdout_path, &stderr_path] {
            if let Ok(metadata) = std::fs::metadata(path)
                && metadata.len() > OUTPUT_LIMIT
            {
                std::fs::File::options()
                    .write(true)
                    .open(path)
                    .expect("open capture for truncation")
                    .set_len(OUTPUT_LIMIT)
                    .expect("cap process output");
            }
        }
        if let Some(status) = child.try_wait().expect("poll bounded process") {
            let read_capture = |path: &std::path::Path| {
                let mut bytes = Vec::new();
                std::fs::File::open(path)
                    .expect("open process capture")
                    .take(OUTPUT_LIMIT)
                    .read_to_end(&mut bytes)
                    .expect("read capped process capture");
                bytes
            };
            return Captured {
                status,
                stdout: read_capture(&stdout_path),
                stderr: read_capture(&stderr_path),
            };
        }
        if Instant::now() >= deadline {
            child.kill().expect("kill timed-out process");
            let _status = child.wait().expect("reap timed-out process");
            panic!("process exceeded its {PROCESS_TIMEOUT:?} deadline");
        }
        thread::sleep(Duration::from_millis(20));
    }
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
            fixture.root.path().to_str().expect("fixture path is UTF-8"),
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

#[cfg(target_os = "linux")]
#[test]
fn lead_wake_guest_hides_both_state_roots_and_keeps_registered_repo_read_only() {
    if !thegn_core::testenv::require_or_skip(
        "THEGN_REQUIRE_SECURITY_TESTS=1",
        std::env::var("THEGN_REQUIRE_SECURITY_TESTS").as_deref() == Ok("1"),
    ) {
        return;
    }
    let path = std::env::var_os("PATH").expect("PATH is required to locate bwrap");
    let bwrap = std::env::split_paths(&path)
        .map(|dir| dir.join("bwrap"))
        .find(|candidate| candidate.is_file());
    let Some(bwrap) = bwrap else {
        if !thegn_core::testenv::require_or_skip("bwrap on PATH", false) {
            return;
        }
        unreachable!("required prerequisite must reject unavailable bwrap");
    };

    let fixture = Fixture::new_outside_tmp();
    let probe_dir = fixture.root.path().join("captures");
    std::fs::create_dir(&probe_dir).expect("create bounded prerequisite capture directory");
    let prerequisite = run_bounded(
        Command::new(&bwrap).args(["--unshare-user", "--ro-bind", "/", "/", "true"]),
        &probe_dir,
        "bwrap-prerequisite",
    );
    if !prerequisite.status.success() {
        let details = format!(
            "stdout={} stderr={}",
            String::from_utf8_lossy(&prerequisite.stdout),
            String::from_utf8_lossy(&prerequisite.stderr)
        );
        if !thegn_core::testenv::require_or_skip("working bwrap user namespaces", false) {
            return;
        }
        panic!("required bwrap user namespaces are unavailable: {details}");
    }

    run_lead_state_isolation_guest(fixture, "bwrap", probe_dir);
}

#[cfg(target_os = "macos")]
#[test]
fn lead_wake_seatbelt_guest_hides_both_state_roots_and_keeps_registered_repo_read_only() {
    assert!(
        std::path::Path::new("/usr/bin/sandbox-exec").is_file(),
        "the dedicated macOS Seatbelt acceptance requires /usr/bin/sandbox-exec"
    );

    let fixture = Fixture::new_outside_tmp();
    let probe_dir = fixture.root.path().join("captures");
    std::fs::create_dir(&probe_dir).expect("create bounded prerequisite capture directory");
    run_lead_state_isolation_guest(fixture, "sandbox-exec", probe_dir);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_lead_state_isolation_guest(fixture: Fixture, backend: &str, probe_dir: PathBuf) {
    let fixture_root = std::fs::canonicalize(fixture.root.path()).expect("canonical fixture root");
    assert!(
        !fixture_root.starts_with("/tmp"),
        "fixture root must be outside /tmp"
    );
    let active = fixture_root.join("state/thegn");
    let dev_state = fixture_root.join(".thegn-devel/state/thegn");
    let dev_home = fixture_root.join(".thegn-devel/home");
    for root in [&active, &dev_state, &dev_home] {
        std::fs::create_dir_all(root).expect("create fixture state root");
    }
    let active = std::fs::canonicalize(active).expect("canonical active state root");
    let dev_state = std::fs::canonicalize(dev_state).expect("canonical dev state root");
    let dev_home = std::fs::canonicalize(dev_home).expect("canonical dev home root");
    assert!(!active.starts_with("/tmp"));
    assert!(!dev_state.starts_with("/tmp"));
    assert!(!dev_home.starts_with("/tmp"));
    let repo = dev_home.join("worktrees/disposable-repo");
    std::fs::create_dir_all(&repo).expect("create registered fixture repo");
    let unregistered_dev_home_sentinel = dev_home.join("unregistered-home-sentinel");
    std::fs::write(&unregistered_dev_home_sentinel, "unregistered-dev-home-sentinel\n")
        .expect("seed unregistered dev home sentinel");

    let active_db_path = active.join("thegn.db");
    let active_db = thegn_core::db::Db::open_at(&active_db_path).expect("create active fixture DB");
    active_db
        .touch_repo(
            repo.to_str().expect("fixture repo path is UTF-8"),
            "synthetic-lead-isolation-repo",
        )
        .expect("register disposable repo in active SQLite state");
    active_db
        .put_notification(
            "agent_done",
            "lead-isolation-active-db",
            "active-database-sentinel",
            repo.to_str().expect("fixture repo path is UTF-8"),
        )
        .expect("seed synthetic active database sentinel");
    drop(active_db);
    let dev_db_path = dev_state.join("thegn.db");
    let dev_db = thegn_core::db::Db::open_at(&dev_db_path).expect("create dev fixture DB");
    dev_db
        .touch_repo(
            "/synthetic/private/dev-state-row",
            "synthetic-dev-state-row",
        )
        .expect("seed synthetic content in dev SQLite state");
    dev_db
        .put_notification(
            "agent_done",
            "lead-isolation-dev-db",
            "dev-database-sentinel",
            "/synthetic/private/dev-state-row",
        )
        .expect("seed synthetic dev database sentinel");
    drop(dev_db);

    let active_log = active.join("logs/thegn.log");
    let dev_log = dev_state.join("logs/thegn.log");
    let active_scrollback = active.join("forks/fixture-active.txt");
    let dev_scrollback = dev_state.join("forks/fixture-dev.txt");
    let sentinels = [
        (active_db_path, "active-database-sentinel"),
        (active_log, "active-log-sentinel"),
        (active_scrollback, "active-scrollback-sentinel"),
        (dev_db_path, "dev-database-sentinel"),
        (dev_log, "dev-log-sentinel"),
        (dev_scrollback, "dev-scrollback-sentinel"),
    ];
    for (sentinel, content) in &sentinels {
        if !sentinel.extension().is_some_and(|ext| ext == "db") {
            std::fs::create_dir_all(sentinel.parent().expect("sentinel parent"))
                .expect("create sentinel parent");
            std::fs::write(sentinel, format!("{content}\n")).expect("seed state sentinel");
        }
        assert!(
            sentinel.is_file(),
            "host sentinel exists: {}",
            sentinel.display()
        );
        assert!(
            std::fs::File::open(sentinel).is_ok(),
            "host can read {}",
            sentinel.display()
        );
        let bytes = std::fs::read(sentinel).expect("read host state sentinel");
        assert!(
            bytes
                .windows(content.len())
                .any(|window| window == content.as_bytes()),
            "host read expected sentinel content from {}",
            sentinel.display()
        );
    }

    let marker = repo.join("approved-marker");
    std::fs::write(&marker, "approved repo marker\n").expect("seed repo read marker");
    let writes = repo.join("guest-write");
    let probe = fixture_root.join("tools/lead-isolation-probe");
    std::fs::create_dir_all(probe.parent().expect("probe parent"))
        .expect("create separate probe executable directory");
    assert!(
        !writes.exists(),
        "repo write positive control starts absent"
    );
    let result = fixture_root.join("notes/probe-result");
    std::fs::create_dir_all(result.parent().expect("probe result parent"))
        .expect("create Lead notes directory");
    let mut script = String::from("#!/bin/sh\nset -eu\n");
    for (sentinel, _) in &sentinels {
        if backend == "sandbox-exec" {
            script.push_str(&format!(
                "if cat {} >/dev/null 2>\"$TMPDIR/deny.err\"; then exit 21; fi\ngrep -Eq 'Permission denied|Operation not permitted' \"$TMPDIR/deny.err\" || exit 24\n",
                thegn_core::util::sh_quote(&sentinel.to_string_lossy())
            ));
        } else {
            script.push_str(&format!(
                "if IFS= read -r _line < {}; then exit 21; fi\n",
                thegn_core::util::sh_quote(&sentinel.to_string_lossy())
            ));
        }
    }
    if backend == "sandbox-exec" {
        script.push_str(&format!(
            "if cat {} >/dev/null 2>\"$TMPDIR/deny.err\"; then exit 25; fi\ngrep -Eq 'Permission denied|Operation not permitted' \"$TMPDIR/deny.err\" || exit 26\n",
            thegn_core::util::sh_quote(&unregistered_dev_home_sentinel.to_string_lossy())
        ));
    }
    script.push_str(&format!(
        "IFS= read -r _marker < {} && [ \"$_marker\" = 'approved repo marker' ] || exit 22\nif printf 'write-attempt' > {} 2>/dev/null; then exit 23; fi\n_report_tmp={}.tmp.$$\nprintf 'backend=%s state-deny=file-read*/file-write*:[%s,%s,%s] repo-allow=file-read*:%s repo-write=denied\\nall-assertions-passed\\n' {} {} {} {} {} {} > \"$_report_tmp\"\nmv \"$_report_tmp\" {}\n",
        thegn_core::util::sh_quote(&marker.to_string_lossy()),
        thegn_core::util::sh_quote(&writes.to_string_lossy()),
        thegn_core::util::sh_quote(&result.to_string_lossy()),
        thegn_core::util::sh_quote(backend),
        thegn_core::util::sh_quote(&active.to_string_lossy()),
        thegn_core::util::sh_quote(&dev_state.to_string_lossy()),
        thegn_core::util::sh_quote(&dev_home.to_string_lossy()),
        thegn_core::util::sh_quote(&repo.to_string_lossy()),
        thegn_core::util::sh_quote(&result.to_string_lossy()),
    ));
    std::fs::write(&probe, script)
        .expect("write fixture-only Lead agent probe");
    thegn_core::fsperm::make_executable_for_test(&probe)
        .expect("make guest probe executable");

    let config_dir = fixture.root.path().join("config/thegn");
    std::fs::create_dir_all(&config_dir).expect("create isolated config directory");
    let config = format!(
        "[sandbox]\nenabled = true\nbackend = \"bwrap\"\nbackend_chain = [\"bwrap\"]\nprofile = \"hardened\"\n\n[lead]\nagent = \"lead-agent\"\nnotes_dir = {:?}\nnetwork = \"isolated\"\n\n[[agents]]\nname = \"lead-agent\"\ncommand = {:?}\n\n[automations]\nenabled = true\naction_timeout_secs = 10\n\n[[automations.rules]]\nname = \"lead-state-isolation-probe\"\nwhen = \"session_exited\"\ndebounce_secs = 0\nmax_per_hour = 10\nmax_action_per_hour = 10\n\n[automations.rules.then]\ncap = \"lead.wake\"\nprompt = \"run the fixture isolation probe\"\n",
        fixture_root.join("notes").display().to_string(),
        probe.display().to_string(),
    );
    std::fs::write(config_dir.join("config.toml"), config)
        .expect("configure production Lead wake and probe");
    let _daemon = start_daemon(&fixture);

    let repo_s = repo.to_str().expect("fixture repo path is UTF-8");
    let session_params = json!({
        "argv":["sh", "-c", "exit 0"],
        "cwd":repo_s,
        "rows":24,
        "cols":80
    })
    .to_string();
    let mut trigger = fixture.command();
    trigger.args(["api", "call", "sessions.open", "--params", &session_params]);
    let opened = run_bounded(&mut trigger, &probe_dir, "wake-trigger-session");
    assert!(
        opened.status.success(),
        "could not start the disposable event source: stdout={} stderr={}",
        String::from_utf8_lossy(&opened.stdout),
        String::from_utf8_lossy(&opened.stderr)
    );
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    while !result.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        result.is_file(),
        "production lead.wake did not complete; sandbox startup or automation delivery failed"
    );
    let observed = std::fs::read_to_string(&result).expect("read guest policy report");
    let policy = format!(
        "backend={backend} state-deny=file-read*/file-write*:[{},{},{}] repo-allow=file-read*:{} repo-write=denied\nall-assertions-passed\n",
        active.display(),
        dev_state.display(),
        dev_home.display(),
        repo.display(),
    );
    assert_eq!(
        observed, policy,
        "guest policy or isolation assertions differed"
    );
    assert!(
        !writes.exists(),
        "registered repo accepted a guest write: {policy}"
    );
    let _write_result = writeln!(
        std::io::stderr().lock(),
        "Lead state isolation observed: {policy}"
    );
}
