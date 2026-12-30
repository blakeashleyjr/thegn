//! Closing a pane sends SIGTERM to its `vercel-exec` bridge. With the default
//! `model_credentials = "none"` the bridge must still leave the unpulled marker
//! and, in stream mode, end the detached remote command (THE-4717).
#![cfg(unix)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use thegn_core::testenv::{IsolatedState, state_env_all};

const SANDBOX: &str = "tg-sigterm";
const START_DEADLINE: Duration = Duration::from_secs(60);
const EXIT_DEADLINE: Duration = Duration::from_secs(20);
/// What a pane owner waits between SIGTERM and SIGKILL (`pty_term_grace` in
/// `src/platform/mod.rs`, which an integration test cannot reach).
const PANE_TERM_GRACE: Duration = Duration::from_millis(300);
/// The bridge's `EXIT_LOCAL_CLOSED`.
const EXIT_LOCAL_CLOSED: u32 = 1;

/// The response head and first line of a log follow that stays open.
const LOG_HEAD: &str = concat!(
    "HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\nconnection: close\r\n\r\n",
    r#"{"stream":"stdout","data":"remote-ready\n"}"#,
    "\n"
);

/// Which request the fake control plane leaves unanswered. Unless it is
/// `/interactive`, that one is refused and the bridge falls back to stream mode.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hold {
    Nothing,
    /// `/interactive` never answers: the bridge stays in its open.
    Interactive,
    /// The command starts, but its log request gets no response headers.
    LogHeaders,
    /// A stdin write never completes.
    Stdin,
    /// The log follow never reports the exit, even after a kill.
    Exit,
}

/// Every request seen, as `METHOD path body`.
#[derive(Clone, Default)]
struct Requests(Arc<(Mutex<Vec<String>>, Condvar)>);

impl Requests {
    fn push(&self, line: String) {
        let (seen, changed) = &*self.0;
        seen.lock().expect("requests lock").push(line);
        changed.notify_all();
    }

    fn all(&self) -> Vec<String> {
        self.0.0.lock().expect("requests lock").clone()
    }

    /// Wait until a request contains `needle`.
    fn wait(&self, needle: &str, timeout: Duration) -> bool {
        let (seen, changed) = &*self.0;
        let guard = seen.lock().expect("requests lock");
        let (_guard, result) = changed
            .wait_timeout_while(guard, timeout, |seen| {
                !seen.iter().any(|line| line.contains(needle))
            })
            .expect("requests wait");
        !result.timed_out()
    }
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    // The bridge may already have gone away.
    let _sent = write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn serve(mut stream: TcpStream, requests: &Requests, hold: Hold) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone connection"));
    let mut request = String::new();
    if reader.read_line(&mut request).unwrap_or(0) == 0 {
        return;
    }
    let mut length = 0_usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().expect("content length");
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("request body");
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default();
    let path = path.split('?').next().unwrap_or_default().to_string();
    requests.push(format!(
        "{method} {path} {}",
        String::from_utf8_lossy(&body)
    ));

    let held = match hold {
        Hold::Interactive => path.ends_with("/interactive"),
        Hold::LogHeaders => path.ends_with("/logs"),
        Hold::Stdin => path.ends_with("/stdin"),
        Hold::Nothing | Hold::Exit => false,
    };
    if held {
        // Held until the bridge hangs up.
        let _closed = reader.read(&mut [0]);
        return;
    }

    if path.ends_with("/interactive") {
        respond(
            &mut stream,
            "403 Forbidden",
            r#"{"error":{"code":"forbidden"}}"#,
        );
    } else if path.ends_with("/logs") {
        // An open log follow: output now, the exit only once a kill arrives.
        let _sent = stream.write_all(LOG_HEAD.as_bytes());
        if hold == Hold::Exit {
            let _closed = reader.read(&mut [0]);
        } else if requests.wait("/kill", START_DEADLINE) {
            let _sent = writeln!(stream, r#"{{"command":{{"id":"cmd_1","exitCode":143}}}}"#);
        }
    } else if path.ends_with("/kill") {
        respond(&mut stream, "200 OK", "{}");
    } else if path.ends_with("/cmd") {
        respond(&mut stream, "200 OK", r#"{"command":{"id":"cmd_1"}}"#);
    } else {
        respond(
            &mut stream,
            "200 OK",
            &format!(
                r#"{{"sandbox":{{"name":"{SANDBOX}","status":"running","currentSessionId":"sess_1"}}}}"#
            ),
        );
    }
}

/// A loopback Vercel control plane. Its threads end with the test process.
fn control_plane(hold: Hold) -> (String, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind control plane");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let requests = Requests::default();
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let seen = seen.clone();
            std::thread::spawn(move || serve(stream, &seen, hold));
        }
    });
    (base, requests)
}

struct Bridge {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
    input: Box<dyn std::io::Write + Send>,
    output: Arc<Mutex<Vec<u8>>>,
}

impl Bridge {
    fn output(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().expect("output lock")).into_owned()
    }

    fn wait_output(&self, needle: &str) -> bool {
        let deadline = Instant::now() + START_DEADLINE;
        while Instant::now() < deadline {
            if self.output().contains(needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// Signal the bridge, which must not have been reaped yet.
    #[expect(
        clippy::disallowed_methods,
        reason = "the process test signals its own bridge child"
    )]
    fn signal(&self, signal: &str) {
        let pid = self.child.process_id().expect("bridge pid");
        let sent = std::process::Command::new("kill")
            .args([signal, &pid.to_string()])
            .status()
            .expect("run kill");
        assert!(sent.success(), "{signal} did not reach the bridge");
    }

    /// Close the pane as its owner does: SIGTERM, then SIGKILL after the grace.
    fn close_pane(&mut self) {
        if self.terminate(PANE_TERM_GRACE).is_none() {
            self.signal("-KILL");
            self.child.wait().expect("reap bridge");
        }
    }

    /// SIGTERM the bridge and wait for it; `None` when it did not exit in time.
    fn terminate(&mut self, timeout: Duration) -> Option<portable_pty::ExitStatus> {
        self.signal("-TERM");
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().expect("poll bridge") {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Only a child that still runs: a reaped child's pid may be reused.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _killed = self.child.kill();
            let _reaped = self.child.wait();
        }
    }
}

/// `thegn vercel-exec` on a PTY, with no `model_credentials` configured.
fn open_bridge(root: &Path, api_base: &str) -> Bridge {
    let config = root.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[env.vx.provider]\nprovider = \"vercel\"\napi_key_env = \"VERCEL_TOKEN\"\napi_base = \"{api_base}\"\nteam_id = \"team_1\"\nproject_id = \"prj_1\"\n"
        ),
    )
    .expect("write config");
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open PTY");
    let mut command = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_thegn"));
    command.cwd(root);
    command.env_clear();
    for (key, value) in state_env_all(root) {
        command.env(key, value);
    }
    command.env("PATH", std::env::var_os("PATH").expect("PATH"));
    // env_clear drops NEXTEST; the child's state-root guard needs it.
    if let Some(nextest) = std::env::var_os("NEXTEST") {
        command.env("NEXTEST", nextest);
    }
    command.env("TERM", "xterm-256color");
    command.env("VERCEL_TOKEN", "fixture-token");
    command.arg("--config");
    command.arg(&config);
    command.args(["vercel-exec", SANDBOX, "--", "sleep", "600"]);
    let child = pair.slave.spawn_command(command).expect("spawn bridge");
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().expect("clone PTY reader");
    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&output);
    std::thread::spawn(move || {
        let mut buffer = [0_u8; 4096];
        while let Ok(count @ 1..) = reader.read(&mut buffer) {
            sink.lock()
                .expect("output lock")
                .extend_from_slice(&buffer[..count]);
        }
    });
    let input = pair.master.take_writer().expect("open PTY writer");
    Bridge {
        child,
        _master: pair.master,
        input,
        output,
    }
}

/// Open a bridge and wait until its stream-mode session shows output.
fn open_stream_bridge(root: &Path, hold: Hold) -> (Bridge, Requests) {
    let (api_base, requests) = control_plane(hold);
    let bridge = open_bridge(root, &api_base);
    assert!(
        bridge.wait_output("remote-ready"),
        "stream mode never started; requests: {:?}; output: {}",
        requests.all(),
        bridge.output()
    );
    (bridge, requests)
}

fn assert_killed(requests: &Requests) {
    let seen = requests.all();
    assert!(
        seen.iter()
            .any(|line| line.contains("/cmd/cmd_1/kill") && line.contains(r#""signal":15"#)),
        "no kill reached the remote command: {seen:?}"
    );
}

fn marker(root: &Path) -> PathBuf {
    root.join("state/thegn/vercel/unpulled").join(SANDBOX)
}

#[test]
fn sigterm_without_an_upload_plan_keeps_the_marker_and_kills_the_command() {
    let state = IsolatedState::new();
    let (mut bridge, requests) = open_stream_bridge(state.root(), Hold::Nothing);
    assert!(
        marker(state.root()).is_file(),
        "the marker is written when the session opens"
    );

    let status = bridge
        .terminate(EXIT_DEADLINE)
        .expect("the bridge exits after SIGTERM");
    assert_eq!(status.exit_code(), 143, "the remote command's exit code");
    assert_killed(&requests);
    assert!(
        marker(state.root()).is_file(),
        "the marker survives SIGTERM"
    );
}

#[test]
fn closing_the_pane_kills_the_command_while_a_stdin_write_hangs() {
    let state = IsolatedState::new();
    let (mut bridge, requests) = open_stream_bridge(state.root(), Hold::Stdin);
    bridge.input.write_all(b"x").expect("type a key");
    bridge.input.flush().expect("flush the key");
    assert!(
        requests.wait("/stdin", START_DEADLINE),
        "the key never reached the control plane: {:?}",
        requests.all()
    );

    bridge.close_pane();
    assert_killed(&requests);
    assert!(marker(state.root()).is_file(), "the marker survives");
}

#[test]
fn closing_the_pane_kills_a_command_whose_log_request_is_unanswered() {
    let state = IsolatedState::new();
    let (api_base, requests) = control_plane(Hold::LogHeaders);
    let mut bridge = open_bridge(state.root(), &api_base);
    assert!(
        requests.wait("/logs", START_DEADLINE),
        "the command never started; requests: {:?}; output: {}",
        requests.all(),
        bridge.output()
    );
    assert!(
        marker(state.root()).is_file(),
        "the marker is written once the command runs"
    );

    bridge.close_pane();
    assert_killed(&requests);
    assert!(marker(state.root()).is_file(), "the marker survives");
}

#[test]
fn closing_the_pane_restores_a_marker_a_pull_cleared() {
    let state = IsolatedState::new();
    let (mut bridge, requests) = open_stream_bridge(state.root(), Hold::Exit);
    // What a successful `thegn env pull` does during the session.
    std::fs::remove_file(marker(state.root())).expect("clear the marker");

    bridge.close_pane();
    assert_killed(&requests);
    assert!(
        marker(state.root()).is_file(),
        "commits made after the pull are flagged although the exit never came"
    );
}

#[test]
fn sigterm_during_the_open_exits_without_starting_a_command() {
    let state = IsolatedState::new();
    let (api_base, requests) = control_plane(Hold::Interactive);
    let mut bridge = open_bridge(state.root(), &api_base);
    assert!(
        requests.wait("/interactive", START_DEADLINE),
        "the open never started; requests: {:?}; output: {}",
        requests.all(),
        bridge.output()
    );
    let status = bridge
        .terminate(EXIT_DEADLINE)
        .expect("the bridge exits after SIGTERM");
    // Compared whole: a child that SIGTERM killed also reports code 1, but
    // carries the signal.
    assert_eq!(
        format!("{status:?}"),
        format!(
            "{:?}",
            portable_pty::ExitStatus::with_exit_code(EXIT_LOCAL_CLOSED)
        ),
        "a normal exit with the local-close code"
    );
    let seen = requests.all();
    assert!(
        !seen.iter().any(|line| line.contains("/cmd")),
        "a command was started after the shutdown: {seen:?}"
    );
    assert!(
        !marker(state.root()).exists(),
        "no session opened, so there is nothing to pull"
    );
}
