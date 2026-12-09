//! Hermetic Vercel Sandbox lifecycle against the shared recorded-response mock.

#[path = "common/vercel_mock_support.rs"]
#[expect(
    dead_code,
    reason = "shared mock support; `sandbox_json` is only used by vercel_mock.rs"
)]
mod vercel_mock;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use thegn_core::vercel::api::{LogLine, SandboxView, SessionStatus};
use thegn_core::vercel::ustar::{TarEntry, ustar};
use thegn_svc::vercel::client::VercelClient;
use vercel_mock::{Mock, Reply};

const NAME: &str = "tg-fixture-1";
const CMD: &str = "cmd_1";
const HAPPY_CALLS: &[&str] = &[
    "POST /v3/sandboxes",
    "GET /v2/sandboxes/tg-fixture-1",
    "POST /v2/sandboxes/sessions/sess_abc123/fs/write",
    "POST /v2/sandboxes/sessions/sess_abc123/interactive",
    "POST /v2/sandboxes/sessions/sess_abc123/cmd",
    "GET /v2/sandboxes/sessions/sess_abc123/cmd/cmd_1/logs",
    "GET /v2/sandboxes/sessions/sess_abc123/cmd/cmd_1/logs",
    "POST /v2/sandboxes/sessions/sess_abc123/fs/read",
    "DELETE /v2/sandboxes/tg-fixture-1",
    "GET /v2/sandboxes/tg-fixture-1",
    "GET /v2/sandboxes",
];
const RM_CALLS: &[&str] = &[
    "POST /v3/sandboxes",
    "GET /v2/sandboxes",
    "DELETE /v2/sandboxes/tg-fixture-1",
    "GET /v2/sandboxes/tg-fixture-1",
    "GET /v2/sandboxes",
];

#[derive(Default)]
struct State {
    created: bool,
    stopped: bool,
    deleted: bool,
    files: HashMap<String, Vec<u8>>,
    saved_files: Option<HashMap<String, Vec<u8>>>,
}

fn fixture(name: &str) -> serde_json::Value {
    let raw = if name == "running" {
        include_str!("fixtures/vercel/sandbox_running.json")
    } else {
        include_str!("fixtures/vercel/sandbox_stopped.json")
    };
    serde_json::from_str(raw).unwrap()
}

fn tar_field(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes).ok()?.split('\0').next()
}

fn extract_upload(cwd: &str, body: &[u8]) -> Option<(String, Vec<u8>)> {
    let mut tar = Vec::new();
    flate2::read::GzDecoder::new(body)
        .read_to_end(&mut tar)
        .ok()?;
    if tar.len() < 1536 || tar.len() % 512 != 0 || &tar[257..263] != b"ustar\0" || tar[156] != b'0'
    {
        return None;
    }
    let name = tar_field(&tar[..100])?;
    let prefix = tar_field(&tar[345..500])?;
    let member = if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    };
    if member.is_empty()
        || member.starts_with('/')
        || member.split('/').any(|p| p.is_empty() || p == "..")
    {
        return None;
    }
    let size = usize::from_str_radix(tar_field(&tar[124..136])?.trim(), 8).ok()?;
    let end = 512usize.checked_add(size)?;
    let trailer = 512usize.checked_add(size.div_ceil(512).checked_mul(512)?)?;
    if end > tar.len()
        || tar.len() < trailer.checked_add(1024)?
        || tar[trailer..].iter().any(|b| *b != 0)
    {
        return None;
    }
    Some((
        format!("{}/{}", cwd.trim_end_matches('/'), member),
        tar[512..end].to_vec(),
    ))
}

fn lifecycle_mock() -> (Mock, Arc<Mutex<State>>) {
    let state = Arc::new(Mutex::new(State::default()));
    let route_state = Arc::clone(&state);
    let mock = Mock::start(move |request| {
        let mut state = route_state.lock().unwrap();
        match (request.method.as_str(), request.path()) {
            ("POST", "/v3/sandboxes") => {
                state.created = true;
                state.deleted = false;
                state.stopped = false;
                Reply::json("200 OK", fixture("running"))
            }
            ("GET", "/v2/sandboxes/tg-fixture-1") if !state.created || state.deleted => {
                vercel_mock::not_found()
            }
            ("GET", "/v2/sandboxes/tg-fixture-1")
                if request.query().get("resume").map(String::as_str) == Some("true") =>
            {
                state.stopped = false;
                state.files = state.saved_files.take().unwrap_or_default();
                Reply::json("200 OK", fixture("running"))
            }
            ("GET", "/v2/sandboxes/tg-fixture-1") => Reply::json(
                "200 OK",
                fixture(if state.stopped { "stopped" } else { "running" }),
            ),
            ("GET", "/v2/sandboxes") => Reply::json(
                "200 OK",
                serde_json::json!({
                    "sandboxes": if state.created && !state.deleted {
                        vec![fixture("running")["sandbox"].clone()]
                    } else {
                        vec![]
                    },
                    "pagination": {"next": null}
                }),
            ),
            ("POST", "/v2/sandboxes/sessions/sess_abc123/stop") => {
                state.stopped = true;
                let files = std::mem::take(&mut state.files);
                state.saved_files = Some(files);
                Reply::json("200 OK", serde_json::json!({}))
            }
            ("POST", "/v2/sandboxes/sessions/sess_abc123/interactive") => Reply::json(
                "200 OK",
                serde_json::json!({
                    "url": "wss://x.vercel.run/pty?ticket=stub",
                    "token": "interactive-ticket"
                }),
            ),
            ("GET", "/v2/sandboxes/sessions/sess_abc123/cmd/cmd_1/logs") => {
                let output = state
                    .files
                    .get("/vercel/sandbox/seed.txt")
                    .cloned()
                    .unwrap_or_default();
                Reply::ndjson(&[
                    serde_json::json!({"stream": "stdout", "data": String::from_utf8_lossy(&output)}),
                    serde_json::json!({"command": {"id": CMD, "exitCode": 0}}),
                ])
            }
            ("POST", "/v2/sandboxes/sessions/sess_abc123/cmd")
                if request.json()["command"] == "cat"
                    && request.json()["args"] == serde_json::json!(["seed.txt"])
                    && state.files.contains_key("/vercel/sandbox/seed.txt") =>
            {
                Reply::json("200 OK", serde_json::json!({"command": {"id": CMD}}))
            }
            ("POST", "/v2/sandboxes/sessions/sess_abc123/cmd") => Reply::json(
                "400 Bad Request",
                serde_json::json!({"error": "command did not use seeded data"}),
            ),
            ("POST", "/v2/sandboxes/sessions/sess_abc123/fs/write") => {
                let cwd = request
                    .headers
                    .get("x-cwd")
                    .map(String::as_str)
                    .unwrap_or("");
                if let Some((path, data)) = extract_upload(cwd, &request.body) {
                    state.files.insert(path, data);
                    Reply::json("200 OK", serde_json::json!({}))
                } else {
                    Reply::json(
                        "400 Bad Request",
                        serde_json::json!({"error": "invalid tar upload"}),
                    )
                }
            }
            ("POST", "/v2/sandboxes/sessions/sess_abc123/fs/read") => {
                let body = request.json();
                let path = body
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                match state.files.get(path) {
                    Some(data) => Reply::new("200 OK", "application/octet-stream", data.clone()),
                    None => Reply::json(
                        "404 Not Found",
                        serde_json::json!({"error": "missing file"}),
                    ),
                }
            }
            ("DELETE", "/v2/sandboxes/tg-fixture-1") => {
                state.deleted = true;
                Reply::json("200 OK", serde_json::json!({}))
            }
            _ => Reply::new("500 Internal Server Error", "text/plain", "unrouted"),
        }
    });
    (mock, state)
}

fn gzip_tar(path: &str, data: &[u8]) -> Vec<u8> {
    let tar = ustar(&[TarEntry {
        path,
        data,
        mode: 0o644,
    }])
    .unwrap();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&tar).unwrap();
    encoder.finish().unwrap()
}

fn methods_and_paths(mock: &Mock) -> String {
    mock.requests()
        .iter()
        .map(|request| format!("{} {}", request.method, request.path()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn create(rt: &tokio::runtime::Runtime, client: &VercelClient) -> SandboxView {
    rt.block_on(client.create(&serde_json::json!({"name": NAME})))
        .expect("create")
}

fn read_file(
    rt: &tokio::runtime::Runtime,
    client: &VercelClient,
    session: &str,
    path: &str,
) -> Vec<u8> {
    rt.block_on(client.fs_read(session, path, 1024))
        .expect("read file")
        .expect("file exists")
}

#[test]
fn vercel_lifecycle_happy_path() {
    let (mock, _) = lifecycle_mock();
    let client = mock.client();
    let rt = vercel_mock::rt();
    let created = create(&rt, &client);
    let looked_up = rt
        .block_on(client.get(&created.name, false))
        .expect("lookup")
        .expect("sandbox exists");
    let session = looked_up.session_id.as_deref().expect("created session id");
    let seed = b"seeded artifact";
    rt.block_on(client.fs_write_targz(session, "/vercel/sandbox", gzip_tar("seed.txt", seed)))
        .expect("seed");
    let ticket = rt
        .block_on(client.interactive(session))
        .expect("open session");
    assert_eq!(ticket.url.host_str(), Some("x.vercel.run"));
    let command = rt
        .block_on(client.run_detached(
            session,
            &serde_json::json!({"command": "cat", "args": ["seed.txt"], "wait": false}),
        ))
        .expect("exec");
    assert_eq!(command, CMD);
    for _reattach in 0..2 {
        let mut logs = rt
            .block_on(client.logs(session, &command))
            .expect("attach logs");
        let mut output = Vec::new();
        let mut exit_code = None;
        while let Some(line) = rt.block_on(logs.receiver_mut().recv()) {
            match line {
                LogLine::Stdout(bytes) => output.extend(bytes),
                LogLine::Command {
                    exit_code: Some(code),
                    ..
                } => exit_code = Some(code),
                LogLine::Error { code, message } => panic!("log error {code}: {message}"),
                _ => {}
            }
        }
        assert_eq!(output, seed);
        assert_eq!(exit_code, Some(0));
    }
    let pulled = read_file(&rt, &client, session, "/vercel/sandbox/seed.txt");
    assert_eq!(pulled, seed.to_vec());
    rt.block_on(client.delete(&created.name)).expect("rm");
    assert!(
        rt.block_on(client.get(&created.name, false))
            .expect("not found")
            .is_none()
    );
    let inventory = rt
        .block_on(client.list_page(None, "tg-"))
        .expect("inventory")
        .0;
    assert!(inventory.is_empty());

    assert_eq!(methods_and_paths(&mock), HAPPY_CALLS.join("\n"));
    mock.assert_custody(&[]);
}

#[test]
fn vercel_lifecycle_snapshot_restore_after_stop() {
    let (mock, _) = lifecycle_mock();
    let client = mock.client();
    let rt = vercel_mock::rt();
    let created = create(&rt, &client);
    let session = created.session_id.as_deref().expect("created session id");
    let marker = b"persisted across snapshot";
    rt.block_on(client.fs_write_targz(session, "/vercel/sandbox", gzip_tar("marker.txt", marker)))
        .expect("seed marker");
    rt.block_on(client.stop(session)).expect("stop");
    let stopped = rt
        .block_on(client.get(&created.name, false))
        .expect("stopped lookup")
        .unwrap();
    assert!(matches!(stopped.status, SessionStatus::Stopped));
    let resumed = rt
        .block_on(client.get(&created.name, true))
        .expect("resume")
        .expect("sandbox exists");
    assert!(matches!(resumed.status, SessionStatus::Running));
    let restored_session = resumed.session_id.as_deref().expect("resumed session id");
    assert_eq!(
        read_file(&rt, &client, restored_session, "/vercel/sandbox/marker.txt"),
        marker.to_vec()
    );
}

#[test]
fn vercel_lifecycle_pull_roundtrips_tar() {
    let (mock, _) = lifecycle_mock();
    let client = mock.client();
    let rt = vercel_mock::rt();
    let created = create(&rt, &client);
    let session = created.session_id.as_deref().expect("created session id");
    let payload: &[u8] = b"roundtrip from ustar";
    assert!(
        rt.block_on(client.fs_write_targz(session, "/vercel/sandbox", vec![1, 2, 3]))
            .is_err()
    );
    let upload = gzip_tar("nested/file.txt", payload);
    rt.block_on(client.fs_write_targz(session, "/vercel/sandbox", upload.clone()))
        .expect("write tar");
    assert_eq!(
        read_file(&rt, &client, session, "/vercel/sandbox/nested/file.txt"),
        payload.to_vec()
    );
    let mut tar = Vec::new();
    flate2::read::GzDecoder::new(upload.as_slice())
        .read_to_end(&mut tar)
        .unwrap();
    // The ustar name field holds the uploaded relative path, NUL-terminated.
    assert_eq!(&tar[..16], b"nested/file.txt\0");
    assert_eq!(&tar[257..263], b"ustar\0");
    let requests = mock.requests();
    assert_eq!(
        requests[2].headers.get("x-cwd").map(String::as_str),
        Some("/vercel/sandbox")
    );
    assert_eq!(
        requests[3].json()["path"].as_str(),
        Some("/vercel/sandbox/nested/file.txt")
    );
}

#[test]
fn vercel_lifecycle_rm_removes_sandbox() {
    let (mock, state) = lifecycle_mock();
    let client = mock.client();
    let rt = vercel_mock::rt();
    let created = create(&rt, &client);
    let (before, _) = rt
        .block_on(client.list_page(None, "tg-"))
        .expect("inventory before delete");
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].name, created.name);
    rt.block_on(client.delete(&created.name)).expect("rm");
    assert!(
        rt.block_on(client.get(&created.name, false))
            .expect("not found")
            .is_none()
    );
    let (inventory, _) = rt
        .block_on(client.list_page(None, "tg-"))
        .expect("inventory after delete");
    assert!(inventory.is_empty());
    assert!(state.lock().unwrap().deleted);
    assert_eq!(methods_and_paths(&mock), RM_CALLS.join("\n"));
}
