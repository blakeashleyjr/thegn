//! THE-4635: SIGKILLing the pane daemon under `thegn agent run --wait --json`
//! must yield one JSON object that says the daemon was lost and names the
//! session and the dispatch row, with the retryable exit code.

use std::path::Path;
use std::process::{Child, Command, Stdio};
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

#[test]
fn killed_daemon_reports_daemon_lost_with_the_row_and_retryable_exit() {
    if !thegn_core::testenv::require_or_skip("Unix sockets and SIGKILL", cfg!(unix)) {
        return;
    }
    let root = tempfile::Builder::new()
        .prefix("tgdl")
        .tempdir_in("/tmp")
        .expect("create short isolated root");
    let root = root.path();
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
    // Create the schema up front, so no child races another to initialize it.
    drop(
        thegn_core::db::Db::open_at(&root.join("state/thegn/thegn.db"))
            .expect("initialize the state database"),
    );
    std::fs::write(
        root.join(".config/thegn/config.toml"),
        "[sandbox]\nenabled = false\n\n[[agents]]\nname = \"probe\"\ncommand = \"sleep 600; :\"\n",
    )
    .expect("write config");
    #[expect(
        clippy::disallowed_methods,
        reason = "process test waits for its fixture's git init"
    )]
    let init = thegn_core::util::git_cmd(&worktree)
        .args(["init", "--quiet"])
        .envs(state_env_all(root))
        .status()
        .expect("git init");
    assert!(init.success());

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

    let run = thegn(root)
        .args(["agent", "run", "--agent", "probe", "--prompt", "hold"])
        .args(["--track", "linear:THE-1", "--wait", "--json", "--worktree"])
        .arg(&worktree)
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
    let status = wait_until("agent run to give up", || {
        run.0.try_wait().expect("poll agent run")
    });
    let mut stdout = String::new();
    std::io::Read::read_to_string(&mut run.0.stdout.take().expect("piped stdout"), &mut stdout)
        .expect("read agent run output");

    assert_eq!(status.code(), Some(2), "retryable exit; stdout: {stdout}");
    let report: serde_json::Value =
        serde_json::from_str(&stdout).expect("exactly one JSON object on stdout");
    assert_eq!(report["error"], "daemon_lost", "{report}");
    assert_eq!(report["status"], "daemon_lost", "{report}");
    assert_eq!(report["session"], session.as_str(), "{report}");
    assert!(report["row"].is_i64(), "{report}");
    assert_eq!(report["exit_code"], serde_json::Value::Null, "{report}");
    assert_eq!(report["row_close"]["status"], "failed", "{report}");
    let message = report["message"].as_str().expect("message");
    assert!(message.contains("did not finish"), "{message}");
}
