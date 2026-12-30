//! THE-4635: SIGKILLing the pane daemon under `thegn agent run --wait --json`
//! must yield one JSON object that says the daemon was lost and names the
//! session and the dispatch row, with the retryable exit code. A stream that is
//! lost while the daemon's fate stays unknown must not claim a loss: it leaves
//! the row open and the stop intent recorded.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use thegn_core::testenv::state_env_all;
use thegn_svc::control::client::{ControlAddr, ControlClient};

const STEP_TIMEOUT: Duration = Duration::from_secs(60);

fn thegn(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
    command
        .env_clear()
        .current_dir(root)
        .envs(state_env_all(root))
        .env("THEGN_INSTANCE", "dev")
        .env("THEGN_DIR", root.join(".thegn"))
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .env("TMPDIR", root)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// The daemon's roster, read over its socket. A CLI per poll would also open
/// the state database, contending with the processes under test.
fn sessions(
    rt: &tokio::runtime::Runtime,
    client: &ControlClient,
) -> Option<Vec<thegn_svc::control::SessionInfo>> {
    rt.block_on(client.sessions()).ok()
}

struct Owned(Child);

impl Drop for Owned {
    #[expect(
        clippy::disallowed_methods,
        reason = "process test owns and reaps its child"
    )]
    fn drop(&mut self) {
        let _kill = self.0.kill();
        let _status = self.0.wait();
    }
}

fn wait_until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + STEP_TIMEOUT;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    worktree: PathBuf,
}

impl Fixture {
    fn db(&self) -> thegn_core::db::Db {
        thegn_core::db::Db::open_at(&self.root.join("state/thegn/thegn.db"))
            .expect("open the state database")
    }
}

/// An isolated instance with a git worktree and a `probe` agent, plus `config`.
fn fixture(config: &str) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("tgdl")
        .tempdir_in("/tmp")
        .expect("create short isolated root");
    let root = dir.path().canonicalize().expect("canonical root");
    let worktree = root.join("wt");
    for dir in [&root.join("runtime"), &worktree] {
        std::fs::create_dir_all(dir).expect("create fixture directory");
    }
    // Redirected roots are accepted only when they carry one instance's marker.
    for dir in ["state/thegn", ".config/thegn", ".thegn"] {
        let dir = root.join(dir);
        std::fs::create_dir_all(&dir).expect("create instance root");
        std::fs::write(
            dir.join("instance"),
            "dev 00000000-0000-5000-8000-000000000001\n",
        )
        .expect("mark instance root");
    }
    std::fs::write(
        root.join(".config/thegn/config.toml"),
        format!(
            "[sandbox]\nenabled = false\n\n[[agents]]\nname = \"probe\"\n\
             command = \"sleep 600; :\"\n\n{config}"
        ),
    )
    .expect("write config");
    #[expect(
        clippy::disallowed_methods,
        reason = "process test waits for its fixture's git init"
    )]
    let init = thegn_core::util::git_cmd(&worktree)
        .args(["init", "--quiet"])
        .envs(state_env_all(&root))
        .status()
        .expect("git init");
    assert!(init.success());
    let fixture = Fixture {
        _dir: dir,
        root,
        worktree,
    };
    // Create the schema up front, so no child races another to initialize it.
    drop(fixture.db());
    fixture
}

/// A tracked `agent run --wait --json` of the `probe` agent in `worktree`.
fn agent_run(root: &Path, worktree: &Path) -> Command {
    let mut command = thegn(root);
    command
        .args(["agent", "run", "--agent", "probe", "--prompt", "hold"])
        .args(["--track", "linear:THE-1", "--wait", "--json", "--worktree"])
        .arg(worktree);
    command
}

/// Wait for `run` to end: its exit code and the one JSON object it printed.
fn finish(run: &mut Owned) -> (Option<i32>, serde_json::Value) {
    let status = wait_until("agent run to give up", || {
        run.0.try_wait().expect("poll agent run")
    });
    let mut stdout = String::new();
    std::io::Read::read_to_string(&mut run.0.stdout.take().expect("piped stdout"), &mut stdout)
        .expect("read agent run output");
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut run.0.stderr.take().expect("piped stderr"), &mut stderr)
        .expect("read agent run errors");
    let report = serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!("expected one JSON object ({error}); stdout: {stdout}; stderr: {stderr}")
    });
    (status.code(), report)
}

#[test]
fn killed_daemon_reports_daemon_lost_with_the_row_and_retryable_exit() {
    if !thegn_core::testenv::require_or_skip("Unix sockets and SIGKILL", cfg!(unix)) {
        return;
    }
    let fixture = fixture("");
    let root = fixture.root.as_path();

    let mut daemon = thegn(root);
    daemon
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut daemon = Owned(daemon.spawn().expect("spawn isolated daemon"));
    let rt = tokio::runtime::Runtime::new().expect("test runtime");
    let client = ControlClient::new(ControlAddr::Unix(
        thegn_core::config::DaemonConfig::default()
            .socket_path(root.join("runtime").to_str(), &root.join("state/thegn")),
    ));
    wait_until("the daemon to answer", || sessions(&rt, &client));

    let run = agent_run(root, &fixture.worktree)
        .spawn()
        .expect("spawn agent run");
    let mut run = Owned(run);
    let session = wait_until("the observer to attach", || {
        if let Ok(Some(status)) = run.0.try_wait() {
            let mut stderr = String::new();
            if let Some(mut pipe) = run.0.stderr.take() {
                let _read = std::io::Read::read_to_string(&mut pipe, &mut stderr);
            }
            panic!("agent run ended early ({status}): {stderr}");
        }
        sessions(&rt, &client)?
            .into_iter()
            .find(|session| session.attached_clients >= 1)
            .map(|session| session.id)
    });

    // `Child::kill` is SIGKILL on Unix.
    daemon.0.kill().expect("SIGKILL the daemon");
    // Only Linux tells an unreaped corpse from a live process.
    #[expect(
        clippy::disallowed_methods,
        reason = "process test owns and reaps its child"
    )]
    let reaped = daemon.0.wait().expect("reap the daemon");
    assert!(!reaped.success());
    let (code, report) = finish(&mut run);

    assert_eq!(code, Some(2), "retryable exit: {report}");
    assert_eq!(report["error"], "daemon_lost", "{report}");
    assert_eq!(report["status"], "daemon_lost", "{report}");
    assert_eq!(report["session"], session.as_str(), "{report}");
    assert!(report["row"].is_i64(), "{report}");
    assert_eq!(report["exit_code"], serde_json::Value::Null, "{report}");
    assert_eq!(report["row_close"]["status"], "failed", "{report}");
    let message = report["message"].as_str().expect("message");
    assert!(message.contains("did not finish"), "{message}");
}

/// A daemon that opens session "s1" and streams it once. After that first
/// attach it refuses every listing and attach.
fn flaky_daemon() -> axum::Router {
    use axum::Json;
    use axum::extract::ws::{Message, WebSocketUpgrade};
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;
    use axum::routing::get;
    use thegn_core::control_wire::{EventFrame, Hello, PROTO_VERSION};

    let session = || thegn_svc::control::SessionInfo {
        id: "s1".into(),
        ..Default::default()
    };
    let attached = Arc::new(AtomicBool::new(false));
    let lost = Arc::clone(&attached);
    let list = move || {
        let lost = lost.load(Ordering::SeqCst);
        async move {
            if lost {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            Json(serde_json::json!({ "sessions": [session()] })).into_response()
        }
    };
    let attach = move |upgrade: WebSocketUpgrade| {
        let again = attached.swap(true, Ordering::SeqCst);
        async move {
            if again {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            upgrade.on_upgrade(|mut socket| async move {
                for frame in [
                    EventFrame::Hello(Hello {
                        proto: PROTO_VERSION,
                        proto_min: PROTO_VERSION,
                        proto_max: PROTO_VERSION,
                        server: "fake daemon".into(),
                        features: Vec::new(),
                        scopes: Vec::new(),
                        limits: Box::default(),
                    }),
                    EventFrame::PaneSnapshot {
                        session: "s1".into(),
                        seq: 0,
                        cols: 80,
                        rows: 24,
                        bytes: b"working\r\n".to_vec(),
                    },
                ] {
                    let frame = Message::Binary(frame.encode().into());
                    if socket.send(frame).await.is_err() {
                        return;
                    }
                }
            })
        }
    };
    axum::Router::new()
        .route(
            "/health",
            get(|| async { Json(serde_json::json!({ "ok": true })) }),
        )
        .route(
            "/v1/sessions",
            get(list).post(move || async move { Json(session()) }),
        )
        .route("/v1/sessions/{session}/attach", get(attach))
}

#[test]
fn failed_reattach_keeps_the_row_open_and_records_the_stop_intent() {
    use thegn_core::store::{NotificationStore as _, WorkspaceStore as _};

    if !thegn_core::testenv::require_or_skip("a short /tmp root", cfg!(unix)) {
        return;
    }
    // A Fly machine bills until stopped, so its run leaves a stop intent.
    let fixture = fixture(
        "[env.vm]\nplacement = \"provider\"\n\n\
         [env.vm.provider]\nprovider = \"fly\"\nid = \"wtvm\"\n",
    );
    let worktree = fixture.worktree.to_str().expect("utf-8 worktree");
    let location =
        thegn_core::remote::GitLoc::provider_db_string(&["fly".to_string()], "/workspace");
    {
        let db = fixture.db();
        db.put_worktree("wt", worktree, worktree, "branch", Some(&location), None)
            .expect("register worktree");
        db.set_worktree_env(worktree, "vm").expect("bind env");
    }
    // Already provisioned, so the run contacts no provider.
    let provisioned = fixture.root.join("state/thegn/provider/provisioned");
    std::fs::create_dir_all(&provisioned).expect("create marker directory");
    std::fs::write(provisioned.join("wtvm"), "1").expect("mark the machine provisioned");

    let rt = tokio::runtime::Runtime::new().expect("test runtime");
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .expect("bind fake daemon");
    let addr = listener.local_addr().expect("fake daemon address");
    // `--track` is refused on a TCP daemon unless it is the listener this
    // host's own daemon published, so publish the fake one the same way.
    thegn_core::fsperm::ensure_private_dir_beneath(
        &fixture.root.join("state"),
        Path::new("thegn/lead-control"),
    )
    .expect("create the Lead control directory")
    .write_owner_only_atomic(
        "control-addr.json",
        serde_json::json!({ "addr": addr.to_string() })
            .to_string()
            .as_bytes(),
    )
    .expect("publish the fake daemon's address");
    rt.spawn(async move {
        axum::serve(listener, flaky_daemon())
            .await
            .expect("serve fake daemon");
    });

    let run = agent_run(&fixture.root, &fixture.worktree)
        .args(["--timeout", "2"])
        .env("THEGN_CHANNEL", "dev")
        .env("THEGN_CONTROL_ADDR", addr.to_string())
        .env("THEGN_CONTROL_TOKEN", "fixture")
        .spawn()
        .expect("spawn agent run");
    let (code, report) = finish(&mut Owned(run));

    assert_eq!(code, Some(2), "retryable exit: {report}");
    assert_eq!(report["error"], "daemon_unreachable", "{report}");
    assert_eq!(report["status"], "unreachable", "{report}");
    assert_eq!(report["session"], "s1", "{report}");
    assert_eq!(report["output_tail"], "working", "{report}");
    assert_eq!(report["stop_after_exit"]["recorded"], true, "{report}");
    assert!(report.get("row_close").is_none(), "{report}");
    let row = report["row"].as_i64().expect("tracked row");

    let db = fixture.db();
    assert_eq!(
        db.get_ui_state("agent_run_stop_after_exit", worktree)
            .expect("read stop intent")
            .as_deref(),
        Some("s1")
    );
    let dispatch = db.get_dispatch(row).expect("read row").expect("row exists");
    assert_eq!(
        dispatch.status,
        thegn_core::issue::AgentDispatchStatus::Running
    );
}
