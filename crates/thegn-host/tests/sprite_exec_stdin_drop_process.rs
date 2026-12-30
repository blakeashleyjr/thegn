//! THE-4665: the real `sprite-exec` command against a loopback exec endpoint
//! that drops the first stream without an exit status.
#![cfg(unix)]

use std::fs::{self, File};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::Uri;
use axum::response::Response;

#[path = "../../../test/support/owned_test_child.rs"]
mod owned_test_child;
use owned_test_child::OwnedChild;

const DEADLINE: Duration = Duration::from_secs(60);
const SESSION_INFO: &str = r#"{"type":"session_info","session_id":"1847","command":"sh","created":1767609000,"cols":0,"rows":0,"is_owner":true,"tty":false}"#;

/// When the endpoint drops the first stream.
#[derive(Clone, Copy)]
enum DropAfter {
    FirstChunk,
    StdinEof,
}

/// Announces session 1847 and drops the first stream. An attach to that session
/// answers with output and exit status 7.
#[derive(Clone)]
struct FakeSprites {
    drop_after: DropAfter,
    requests: Arc<Mutex<Vec<String>>>,
    stdin: Arc<Mutex<Vec<u8>>>,
}

async fn open(State(fake): State<FakeSprites>, uri: Uri, upgrade: WebSocketUpgrade) -> Response {
    fake.requests.lock().unwrap().push(uri.path().to_string());
    upgrade.on_upgrade(move |ws| serve_then_drop(ws, fake))
}

async fn serve_then_drop(mut ws: WebSocket, fake: FakeSprites) {
    if ws.send(Message::Text(SESSION_INFO.into())).await.is_err() {
        return;
    }
    // Reading also answers the client's pings, which must not count as proof
    // that the remote process read its stdin.
    while let Some(Ok(message)) = ws.recv().await {
        let Message::Binary(frame) = message else {
            continue;
        };
        match frame.split_first() {
            Some((0, chunk)) => {
                fake.stdin.lock().unwrap().extend_from_slice(chunk);
                if matches!(fake.drop_after, DropAfter::FirstChunk) {
                    return;
                }
            }
            Some((4, _)) => return,
            _ => {}
        }
    }
}

async fn attach(State(fake): State<FakeSprites>, uri: Uri, upgrade: WebSocketUpgrade) -> Response {
    fake.requests.lock().unwrap().push(uri.path().to_string());
    upgrade.on_upgrade(|mut ws| async move {
        for frame in [b"\x01resumed\n".to_vec(), vec![3, 7]] {
            if ws.send(Message::Binary(frame.into())).await.is_err() {
                return;
            }
        }
        // Read until the client leaves, so no unread data resets the socket.
        while let Some(Ok(_)) = ws.recv().await {}
    })
}

struct Run {
    status: ExitStatus,
    stdout: String,
    stderr: String,
    requests: Vec<String>,
    remote_stdin: Vec<u8>,
}

/// Run `thegn sprite-exec dev -- cat` with `input` piped to its stdin.
async fn sprite_exec(drop_after: DropAfter, input: &[u8]) -> Run {
    let fake = FakeSprites {
        drop_after,
        requests: Arc::default(),
        stdin: Arc::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .route("/v1/sprites/{id}/exec", axum::routing::get(open))
        .route(
            "/v1/sprites/{id}/exec/{session}",
            axum::routing::get(attach),
        )
        .with_state(fake.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let root = Arc::new(tempfile::tempdir().unwrap());
    for name in ["home", "config", "state", "cache", "runtime"] {
        fs::create_dir(root.path().join(name)).unwrap();
    }
    let config = root.path().join("config/sprites.toml");
    fs::write(
        &config,
        format!(
            "[env.fake.provider]\nprovider = \"sprites\"\napi_base = \"http://{addr}/v1\"\napi_key_env = \"FAKE_SPRITES_TOKEN\"\n"
        ),
    )
    .unwrap();
    let stdout = root.path().join("stdout");
    let stderr = root.path().join("stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
    command
        .env_clear()
        .current_dir(root.path())
        .env("HOME", root.path().join("home"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
        .env("TMPDIR", root.path())
        .env("THEGN_NO_MIGRATE", "1")
        .env("FAKE_SPRITES_TOKEN", "fixture-token")
        .arg("--config")
        .arg(&config)
        .args(["sprite-exec", "dev", "--", "cat"])
        .stdin(Stdio::piped())
        .stdout(File::create(&stdout).unwrap())
        .stderr(File::create(&stderr).unwrap());
    let mut child = OwnedChild::spawn(&mut command, Arc::clone(&root));
    {
        use std::io::Write as _;
        // Dropping the pipe is the local EOF.
        let mut pipe = child.take_stdin().unwrap();
        pipe.write_all(input).unwrap();
    }
    let until = Instant::now() + DEADLINE;
    let status = loop {
        if let Some(status) = child.poll() {
            break status;
        }
        assert!(
            Instant::now() < until,
            "sprite-exec did not exit; stderr: {}",
            fs::read_to_string(&stderr).unwrap()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    server.abort();
    let requests = fake.requests.lock().unwrap().clone();
    let remote_stdin = fake.stdin.lock().unwrap().clone();
    Run {
        status,
        stdout: fs::read_to_string(&stdout).unwrap(),
        stderr: fs::read_to_string(&stderr).unwrap(),
        requests,
        remote_stdin,
    }
}

/// The endpoint took the input, and in the second case the EOF as well, but
/// nothing proves that the remote process read it.
#[tokio::test]
async fn a_drop_after_piped_stdin_fails_loudly_and_never_reattaches() {
    for drop_after in [DropAfter::FirstChunk, DropAfter::StdinEof] {
        let run = sprite_exec(drop_after, b"payload").await;
        assert_eq!(run.remote_stdin, b"payload", "stderr: {}", run.stderr);
        assert_eq!(run.status.code(), Some(1), "stderr: {}", run.stderr);
        assert!(
            run.stderr.contains("some input may be lost"),
            "stderr: {}",
            run.stderr
        );
        assert_eq!(run.stdout, "", "stdout carries only remote bytes");
        assert_eq!(
            run.requests,
            ["/v1/sprites/dev/exec"],
            "no attach request may follow"
        );
    }
}

#[tokio::test]
async fn a_drop_with_no_stdin_sent_reattaches_and_returns_the_resumed_status() {
    let run = sprite_exec(DropAfter::StdinEof, b"").await;
    assert_eq!(run.remote_stdin, b"");
    assert_eq!(run.status.code(), Some(7), "stderr: {}", run.stderr);
    assert_eq!(run.stdout, "resumed\n");
    assert!(
        !run.stderr.contains("some input may be lost"),
        "stderr: {}",
        run.stderr
    );
    assert_eq!(
        run.requests,
        ["/v1/sprites/dev/exec", "/v1/sprites/dev/exec/1847"]
    );
}
