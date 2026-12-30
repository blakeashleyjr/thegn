#[cfg(unix)]
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use thegn_core::testenv::state_env_all;

const EXIT_TIMEOUT: Duration = Duration::from_secs(12);
// Daemon cold start on a loaded macOS host exceeds 5s; same budget as
// daemon_scope_isolation_process's DAEMON_BIND_DEADLINE.
const BIND_TIMEOUT: Duration = Duration::from_secs(if cfg!(target_os = "macos") { 60 } else { 10 });

#[expect(
    clippy::disallowed_methods,
    reason = "process regression test owns and reaps the daemon child"
)]
fn signal_at_socket_bind(mut command: Command, socket: &Path) -> (ExitStatus, bool) {
    let mut child: Child = command.spawn().expect("spawn isolated daemon");
    let bind_deadline = Instant::now() + BIND_TIMEOUT;
    while !socket.exists() && Instant::now() < bind_deadline {
        // A daemon that refused to start must fail now, not after the budget.
        if let Ok(Some(status)) = child.try_wait() {
            panic!(
                "daemon exited before binding {} ({status})",
                socket.display()
            );
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if !socket.exists() {
        child
            .kill()
            .expect("kill daemon that did not bind its socket");
        let _status = child.wait().expect("reap daemon that did not bind");
        panic!("daemon did not create its socket before the bind deadline");
    }

    let signal = Command::new("kill")
        .arg("-TERM")
        .arg(child.id().to_string())
        .status()
        .expect("run kill utility for owned daemon child");
    if !signal.success() {
        child
            .kill()
            .expect("kill daemon after SIGTERM delivery failed");
        let _status = child
            .wait()
            .expect("reap daemon after SIGTERM delivery failed");
        panic!("SIGTERM did not reach daemon after socket bind: {signal}");
    }

    let exit_deadline = Instant::now() + EXIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < exit_deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) | Err(_) => {
                child
                    .kill()
                    .expect("kill daemon after graceful-shutdown timeout");
                let _status = child
                    .wait()
                    .expect("reap daemon after graceful-shutdown timeout");
                panic!("daemon did not exit within {EXIT_TIMEOUT:?} after SIGTERM");
            }
        }
    };
    (status, !socket.exists())
}

#[test]
fn sigterm_immediately_after_daemon_socket_bind_unlinks_socket() {
    if !thegn_core::testenv::require_or_skip("Unix sockets and SIGTERM", cfg!(unix)) {
        return;
    }

    // Each iteration owns independent XDG roots, so daemon registry state from
    // an earlier child cannot make a later socket bind exit as AlreadyRunning.
    for iteration in 0..10 {
        let root = tempfile::Builder::new()
            .prefix("tgds")
            .tempdir_in("/tmp")
            .expect("create short isolated daemon root");
        let runtime = root.path().join("runtime");
        std::fs::create_dir(&runtime).expect("create isolated runtime directory");
        let socket = runtime.join("d.sock");
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .env_clear()
            .current_dir(root.path())
            .envs(state_env_all(root.path()))
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("TMPDIR", root.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .args(["daemon", "--socket"])
            .arg(&socket);

        let (status, socket_removed) = signal_at_socket_bind(command, &socket);
        assert!(
            status.success(),
            "daemon iteration {iteration} should exit successfully after SIGTERM"
        );
        assert!(
            socket_removed,
            "daemon iteration {iteration} must unlink its socket after SIGTERM"
        );
    }
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "process regression test owns and reaps the daemon and CLI children"
)]
#[test]
fn sigterm_with_stalled_sse_reader_reaps_session_and_cleans_daemon_state() {
    if !thegn_core::testenv::require_or_skip("Unix sockets and SIGTERM", cfg!(unix)) {
        return;
    }

    let root = tempfile::Builder::new()
        .prefix("tgds")
        .tempdir_in("/tmp")
        .expect("create short isolated daemon root");
    let runtime = root.path().join("runtime");
    std::fs::create_dir(&runtime).expect("create isolated runtime directory");
    let socket = runtime.join("d.sock");
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_thegn"));
    daemon
        .env_clear()
        .current_dir(root.path())
        .envs(state_env_all(root.path()))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("TMPDIR", root.path())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args(["daemon", "--socket"])
        .arg(&socket);
    let mut child = daemon.spawn().expect("spawn isolated daemon");

    let bind_deadline = Instant::now() + BIND_TIMEOUT;
    while !socket.exists() && Instant::now() < bind_deadline {
        if let Ok(Some(status)) = child.try_wait() {
            panic!(
                "daemon exited before binding {} ({status})",
                socket.display()
            );
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(socket.exists(), "daemon did not bind its control socket");

    let params = serde_json::json!({
        "argv": ["sh", "-c", "while :; do printf '%4096s' x; done"],
        "cwd": root.path().to_str().expect("utf-8 root"),
        "rows": 24,
        "cols": 80,
    })
    .to_string();
    let output = Command::new(env!("CARGO_BIN_EXE_thegn"))
        .env_clear()
        .current_dir(root.path())
        .envs(state_env_all(root.path()))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("TMPDIR", root.path())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .args(["api", "call", "sessions.open", "--params", &params])
        .output()
        .expect("open live session through daemon API");
    assert!(
        output.status.success(),
        "sessions.open failed; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let list_sessions = || {
        Command::new(env!("CARGO_BIN_EXE_thegn"))
            .env_clear()
            .current_dir(root.path())
            .envs(state_env_all(root.path()))
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("TMPDIR", root.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .args(["session", "list", "--json", "--live"])
            .output()
            .expect("list live sessions")
    };
    let session_deadline = Instant::now() + BIND_TIMEOUT;
    let (session_id, session_pid) = loop {
        let listed = list_sessions();
        if listed.status.success()
            && let Ok(rows) = serde_json::from_slice::<serde_json::Value>(&listed.stdout)
            && let Some(row) = rows.as_array().and_then(|rows| rows.first())
            && let (Some(id), Some(pid)) = (
                row.get("id").and_then(serde_json::Value::as_str),
                row.get("pid").and_then(serde_json::Value::as_u64),
            )
        {
            break (id.to_owned(), pid);
        }
        assert!(
            Instant::now() < session_deadline,
            "session did not become live"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(!session_id.is_empty(), "live session has a stable id");

    let db_path = root.path().join("state/thegn/thegn.db");
    let db = thegn_core::db::Db::open_at(&db_path).expect("open isolated state DB");
    use thegn_core::store::ControlStore as _;
    assert_eq!(db.daemons().expect("daemon registry rows").len(), 1);

    let mut sse =
        std::os::unix::net::UnixStream::connect(&socket).expect("connect local SSE client");
    sse.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("bound SSE response-header read");
    sse.write_all(
        b"GET /v1/events/sse HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n",
    )
    .expect("request local SSE stream");
    let mut response = Vec::new();
    let mut chunk = [0_u8; 1024];
    while !response.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = sse.read(&mut chunk).expect("read SSE response headers");
        assert_ne!(read, 0, "daemon closed before the SSE response started");
        response.extend_from_slice(&chunk[..read]);
    }
    assert!(
        response.starts_with(b"HTTP/1.1 200") || response.starts_with(b"HTTP/1.0 200"),
        "SSE request was not accepted: {}",
        String::from_utf8_lossy(&response)
    );
    // The session floods this unread SSE connection until Hyper is blocked on
    // socket capacity. Keep the client socket open through daemon teardown.
    std::thread::sleep(Duration::from_secs(2));

    let signal = Command::new("kill")
        .arg("-TERM")
        .arg(child.id().to_string())
        .status()
        .expect("run kill utility for owned daemon child");
    assert!(signal.success(), "SIGTERM did not reach daemon: {signal}");

    let exit_deadline = Instant::now() + EXIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < exit_deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) | Err(_) => {
                child.kill().expect("kill daemon after shutdown timeout");
                let _status = child.wait().expect("reap daemon after shutdown timeout");
                panic!("daemon did not exit within {EXIT_TIMEOUT:?} after SIGTERM");
            }
        }
    };
    assert!(status.success(), "daemon should exit cleanly after SIGTERM");
    assert!(
        !pid_alive(session_pid),
        "session process {session_pid} must be reaped during daemon teardown"
    );
    assert!(!socket.exists(), "daemon socket file must be removed");
    assert!(
        db.daemons()
            .expect("daemon registry rows after shutdown")
            .is_empty(),
        "daemon registry row must be retired"
    );
    let records = lifecycle_records(root.path());
    assert!(
        records.iter().any(|r| r["event"] == "start"),
        "no start record: {records:?}"
    );
    assert!(
        records
            .iter()
            .any(|r| r["event"] == "exit" && r["reason"] == "sigterm"),
        "no sigterm exit record: {records:?}"
    );
    drop(sse);
}

/// The daemon's lifecycle record lines under an isolated state root.
#[cfg(unix)]
fn lifecycle_records(root: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(root.join("state/thegn/daemon-lifecycle.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "process regression test owns, kills and reaps both daemon children"
)]
#[test]
fn a_killed_daemon_is_recorded_as_vanished_by_the_next_start() {
    if !thegn_core::testenv::require_or_skip("Unix sockets and SIGKILL", cfg!(unix)) {
        return;
    }
    use thegn_core::store::ControlStore as _;

    let root = tempfile::Builder::new()
        .prefix("tgds")
        .tempdir_in("/tmp")
        .expect("create short isolated daemon root");
    let runtime = root.path().join("runtime");
    std::fs::create_dir(&runtime).expect("create isolated runtime directory");
    let socket = runtime.join("d.sock");
    let spawn = || {
        Command::new(env!("CARGO_BIN_EXE_thegn"))
            .env_clear()
            .current_dir(root.path())
            .envs(state_env_all(root.path()))
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("TMPDIR", root.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .args(["daemon", "--socket"])
            .arg(&socket)
            .spawn()
            .expect("spawn isolated daemon")
    };
    // Poll while the daemon is alive; kill and reap it before failing.
    let wait_for = |child: &mut Child, what: &str, ready: &dyn Fn() -> bool| {
        let deadline = Instant::now() + BIND_TIMEOUT;
        while !ready() {
            let exited = child.try_wait().ok().flatten();
            if exited.is_some() || Instant::now() >= deadline {
                child.kill().expect("kill stuck daemon");
                let _status = child.wait().expect("reap stuck daemon");
                panic!("daemon never {what} (exited: {exited:?})");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    let db_path = root.path().join("state/thegn/thegn.db");
    // The socket is bound after the daemon has opened (and migrated) its DB.
    let registered = || {
        socket.exists()
            && thegn_core::db::Db::open_at(&db_path)
                .ok()
                .and_then(|db| db.daemons().ok())
                .is_some_and(|rows| !rows.is_empty())
    };
    let mut first = spawn();
    wait_for(&mut first, "registered", &registered);
    let first_pid = u64::from(first.id());
    first.kill().expect("SIGKILL the first daemon");
    // Reaped before the restart: a zombie pid can still read as alive.
    let _status = first.wait().expect("reap the killed daemon");

    let mut second = spawn();
    let vanished = || {
        lifecycle_records(root.path())
            .iter()
            .any(|r| r["event"] == "vanished" && r["pid"].as_u64() == Some(first_pid))
    };
    wait_for(&mut second, "recorded the vanished daemon", &vanished);
    second.kill().expect("stop the second daemon");
    let _status = second.wait().expect("reap the second daemon");
}

/// Kills and reaps its daemon on drop, so a failed assertion cannot leak it.
#[cfg(unix)]
struct OwnedDaemon(Child);

#[cfg(unix)]
impl Drop for OwnedDaemon {
    #[expect(
        clippy::disallowed_methods,
        reason = "process regression test owns and reaps the daemon child"
    )]
    fn drop(&mut self) {
        // Harmless for a daemon that was already reaped. Never panic here: this
        // also runs while a failed test unwinds.
        if self.0.kill().is_ok() {
            let _status = self.0.wait();
        }
    }
}

/// An isolated state root whose config is the default unless a test writes one.
#[cfg(unix)]
struct DaemonRoot {
    root: tempfile::TempDir,
    runtime: std::path::PathBuf,
    socket: std::path::PathBuf,
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "process regression test owns, stops and reaps its daemon and CLI children"
)]
impl DaemonRoot {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("tgds")
            .tempdir_in("/tmp")
            .expect("create short isolated daemon root");
        let runtime = root.path().join("runtime");
        std::fs::create_dir(&runtime).expect("create isolated runtime directory");
        let socket = runtime.join("d.sock");
        Self {
            root,
            runtime,
            socket,
        }
    }

    fn thegn(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .env_clear()
            .current_dir(self.root.path())
            .envs(state_env_all(self.root.path()))
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("TMPDIR", self.root.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::null());
        command
    }

    /// Start a daemon, run `stop` once it is registered, and reap it.
    fn run_daemon(&self, stop: impl FnOnce(&mut Child)) {
        use thegn_core::store::ControlStore as _;
        let mut daemon = OwnedDaemon(
            self.thegn()
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .args(["daemon", "--socket"])
                .arg(&self.socket)
                .spawn()
                .expect("spawn isolated daemon"),
        );
        let pid = i64::from(daemon.0.id());
        let db_path = self.root.path().join("state/thegn/thegn.db");
        // The socket is bound after the daemon has opened (and migrated) its DB.
        let registered = || {
            self.socket.exists()
                && thegn_core::db::Db::open_at(&db_path)
                    .ok()
                    .and_then(|db| db.daemons().ok())
                    .is_some_and(|rows| rows.iter().any(|row| row.pid == pid))
        };
        let deadline = Instant::now() + BIND_TIMEOUT;
        // An idle daemon may already be gone again; its record tells.
        while !registered() && daemon.0.try_wait().ok().flatten().is_none() {
            assert!(Instant::now() < deadline, "daemon never registered");
            std::thread::sleep(Duration::from_millis(10));
        }
        stop(&mut daemon.0);
        let deadline = Instant::now() + EXIT_TIMEOUT;
        while daemon.0.try_wait().expect("poll daemon").is_none() {
            assert!(
                Instant::now() < deadline,
                "daemon did not exit within {EXIT_TIMEOUT:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn stop_by_rpc(&self) {
        let output = self
            .thegn()
            .args(["daemon", "stop"])
            .output()
            .expect("run daemon stop");
        assert!(output.status.success(), "daemon stop failed: {output:?}");
    }

    fn doctor(&self) -> (String, serde_json::Value) {
        let run = |args: &[&str]| {
            // Doctor exits non-zero for unrelated findings; only its output matters.
            self.thegn().args(args).output().expect("run doctor").stdout
        };
        let text = String::from_utf8_lossy(&run(&["doctor"])).into_owned();
        let line = text
            .lines()
            .find(|line| line.trim_start().starts_with("last exit"))
            .unwrap_or_else(|| panic!("doctor printed no last exit: {text}"))
            .to_owned();
        let json: serde_json::Value =
            serde_json::from_slice(&run(&["doctor", "--json"])).expect("doctor JSON");
        (line, json["identification"]["last_daemon_exit"].clone())
    }
}

/// THE-4803: `[log]` is at its default here, so the record is the only evidence.
#[cfg(unix)]
#[test]
fn doctor_reports_an_rpc_stop_and_then_a_killed_daemon() {
    if !thegn_core::testenv::require_or_skip("Unix sockets and SIGKILL", cfg!(unix)) {
        return;
    }
    let daemon = DaemonRoot::new();

    daemon.run_daemon(|_| daemon.stop_by_rpc());
    let (line, json) = daemon.doctor();
    assert!(line.contains("reason rpc, 0 live session(s)"), "{line}");
    assert_eq!(json["event"], "exit");
    assert_eq!(json["reason"], "rpc");
    for field in ["daemon_id", "pid", "version", "sessions", "uptime_ms"] {
        assert!(!json[field].is_null(), "no {field}: {json}");
    }

    let mut killed_pid = 0;
    daemon.run_daemon(|child| {
        killed_pid = child.id();
        child.kill().expect("SIGKILL the daemon");
    });
    daemon.run_daemon(|child| {
        // Read while the successor lives: its own exit would be newer.
        let (line, json) = daemon.doctor();
        child.kill().expect("stop the successor daemon");
        assert!(line.contains("vanished without teardown"), "{line}");
        assert_eq!(json["event"], "vanished");
        assert_eq!(json["pid"], killed_pid);
        assert!(json["last_heartbeat_ms"].is_i64(), "{json}");
    });
}

/// THE-4803: only the idle window is configured; `[log]` stays at its default.
#[cfg(unix)]
#[test]
fn doctor_reports_an_idle_exit() {
    if !thegn_core::testenv::require_or_skip("Unix sockets", cfg!(unix)) {
        return;
    }
    let daemon = DaemonRoot::new();
    let config = daemon.root.path().join(".config/thegn");
    std::fs::create_dir_all(&config).expect("create config directory");
    std::fs::write(config.join("config.toml"), "[daemon]\nidle_exit_secs = 1\n")
        .expect("write config");

    daemon.run_daemon(|_| {});

    let (line, json) = daemon.doctor();
    assert!(line.contains("reason idle"), "{line}");
    assert_eq!(json["reason"], "idle");
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "process regression test probes whether the daemon-owned session still exists"
)]
fn pid_alive(pid: u64) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
        || Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
}
