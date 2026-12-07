//! Hermetic Vercel Sandbox lifecycle against the same recorded-response mock.

#[path = "vercel_mock.rs"]
mod vercel_mock;

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use thegn_core::vercel::api::LogLine;
use thegn_core::vercel::ustar::{TarEntry, ustar};
use vercel_mock::{Mock, Reply};

const NAME: &str = "tg-fixture-1";
const SESSION: &str = "sess_abc123";
const CMD: &str = "cmd_1";

#[derive(Default)]
struct State {
    stopped: bool,
    deleted: bool,
    file: Vec<u8>,
}

fn fixture(name: &str) -> serde_json::Value {
    let raw = match name {
        "running" => include_str!("fixtures/vercel/sandbox_running.json"),
        "stopped" => include_str!("fixtures/vercel/sandbox_stopped.json"),
        _ => unreachable!(),
    };
    let mut value: serde_json::Value = serde_json::from_str(raw).unwrap();
    value["sandbox"]["name"] = NAME.into();
    value
}

fn lifecycle_mock() -> (Mock, Arc<Mutex<State>>) {
    let state = Arc::new(Mutex::new(State::default()));
    let route_state = Arc::clone(&state);
    let mock = Mock::start(move |request| {
        let mut state = route_state.lock().unwrap();
        match (request.method.as_str(), request.path()) {
            ("POST", "/v3/sandboxes") => Reply::json("200 OK", fixture("running")),
            ("GET", "/v2/sandboxes/tg-fixture-1") if state.deleted => Reply::json(
                "404 Not Found",
                serde_json::json!({"error": {"code": "not_found"}}),
            ),
            ("GET", "/v2/sandboxes/tg-fixture-1")
                if request.query().get("resume").map(String::as_str) == Some("true") =>
            {
                state.stopped = false;
                Reply::json("200 OK", fixture("running"))
            }
            ("GET", "/v2/sandboxes/tg-fixture-1") => Reply::json(
                "200 OK",
                fixture(if state.stopped { "stopped" } else { "running" }),
            ),
            ("GET", "/v2/sandboxes") => Reply::json(
                "200 OK",
                serde_json::json!({
                    "sandboxes": if state.deleted {
                        vec![]
                    } else {
                        vec![fixture("running")["sandbox"].clone()]
                    },
                    "pagination": {"next": null}
                }),
            ),
            ("POST", "/v2/sandboxes/sessions/sess_abc123/stop") => {
                state.stopped = true;
                Reply::json("200 OK", serde_json::json!({}))
            }
            ("POST", "/v2/sandboxes/sessions/sess_abc123/interactive") => Reply::json(
                "200 OK",
                serde_json::json!({
                    "url": "wss://x.vercel.run/pty?ticket=stub",
                    "token": "interactive-ticket"
                }),
            ),
            ("GET", "/v2/sandboxes/sessions/sess_abc123/cmd/cmd_1/logs") => Reply::ndjson(&[
                serde_json::json!({"stream": "stdout", "data": "pull me"}),
                serde_json::json!({"command": {"id": CMD, "exitCode": 0}}),
            ]),
            ("POST", "/v2/sandboxes/sessions/sess_abc123/cmd") => Reply::json(
                "200 OK",
                serde_json::json!({"command": {"id": CMD}}),
            ),
            ("POST", "/v2/sandboxes/sessions/sess_abc123/fs/write") => {
                let mut tar = Vec::new();
                if flate2::read::GzDecoder::new(request.body.as_slice())
                    .read_to_end(&mut tar)
                    .is_ok()
                    && tar.len() >= 1024
                {
                    let size = u64::from_str_radix(
                        std::str::from_utf8(&tar[124..136])
                            .unwrap()
                            .trim_matches('\0')
                            .trim(),
                        8,
                    )
                    .unwrap_or(0) as usize;
                    if 512 + size <= tar.len() {
                        state.file = tar[512..512 + size].to_vec();
                    }
                }
                Reply::json("200 OK", serde_json::json!({}))
            }
            ("POST", "/v2/sandboxes/sessions/sess_abc123/fs/read") => {
                Reply::new("200 OK", "application/octet-stream", state.file.clone())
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

#[test]
fn vercel_lifecycle_happy_path() {
    let (mock, _) = lifecycle_mock();
    let client = mock.client();
    let rt = vercel_mock::rt();
    rt.block_on(client.create(&serde_json::json!({
        "name": NAME,
        "projectId": vercel_mock::PROJECT
    })))
        .expect("create");
    let view = rt.block_on(client.get(NAME, false)).unwrap().unwrap();
    assert_eq!(view.name, NAME);
    let ticket = rt.block_on(client.interactive(SESSION)).expect("open session");
    assert_eq!(ticket.url.host_str(), Some("x.vercel.run"));
    rt.block_on(client.fs_write_targz(
        SESSION,
        "/vercel/sandbox",
        gzip_tar("seed.txt", b"seed"),
    ))
        .expect("seed");
    let command = rt
        .block_on(client.run_detached(
            SESSION,
            &serde_json::json!({"command": "cat", "args": ["seed.txt"], "wait": false}),
        ))
        .expect("exec");
    assert_eq!(command, CMD);
    for _reattach in 0..2 {
        let mut logs = rt.block_on(client.logs(SESSION, &command)).unwrap();
        let mut output = Vec::new();
        while let Some(line) = rt.block_on(logs.receiver_mut().recv()) {
            if let LogLine::Stdout(bytes) = line {
                output.extend(bytes);
            }
        }
        assert_eq!(output, b"pull me");
    }
    rt.block_on(client.delete(NAME)).expect("rm");
    let (inventory, _) = rt.block_on(client.list_page(None, "tg-")).unwrap();
    assert!(inventory.is_empty());

    let requests = mock.requests();
    let paths: Vec<_> = requests.iter().map(|r| (r.method.as_str(), r.path())).collect();
    assert_eq!(paths[0], ("POST", "/v3/sandboxes"));
    assert_eq!(paths[1], ("GET", "/v2/sandboxes/tg-fixture-1"));
    assert_eq!(
        paths[2],
        ("POST", "/v2/sandboxes/sessions/sess_abc123/interactive")
    );
    assert_eq!(paths[3], ("POST", "/v2/sandboxes/sessions/sess_abc123/fs/write"));
    assert_eq!(paths[4], ("POST", "/v2/sandboxes/sessions/sess_abc123/cmd"));
    assert_eq!(
        paths[5],
        ("GET", "/v2/sandboxes/sessions/sess_abc123/cmd/cmd_1/logs")
    );
    assert_eq!(paths[6], paths[5]);
    assert_eq!(paths[7], ("DELETE", "/v2/sandboxes/tg-fixture-1"));
    assert_eq!(paths[8], ("GET", "/v2/sandboxes"));
    mock.assert_custody(&[]);
}

#[test]
fn vercel_lifecycle_snapshot_restore_after_stop() {
    let (mock, _) = lifecycle_mock();
    let client = mock.client();
    let rt = vercel_mock::rt();
    rt.block_on(client.create(&serde_json::json!({"name": NAME}))).unwrap();
    rt.block_on(client.stop(SESSION)).expect("stop");
    assert_eq!(
        rt.block_on(client.get(NAME, false)).unwrap().unwrap().status,
        thegn_core::vercel::api::SessionStatus::Stopped
    );
    let resumed = rt.block_on(client.get(NAME, true)).unwrap().unwrap();
    assert_eq!(resumed.status, thegn_core::vercel::api::SessionStatus::Running);
    let requests = mock.requests();
    assert_eq!(requests[1].path(), "/v2/sandboxes/sessions/sess_abc123/stop");
    assert_eq!(
        requests[3].query().get("resume").map(String::as_str),
        Some("true")
    );
    mock.assert_custody(&[]);
}

#[test]
fn vercel_lifecycle_pull_roundtrips_tar() {
    let (mock, state) = lifecycle_mock();
    let client = mock.client();
    let rt = vercel_mock::rt();
    let payload: &[u8] = b"roundtrip from ustar";
    rt.block_on(client.fs_write_targz(
        SESSION,
        "/vercel/sandbox",
        gzip_tar("nested/file.txt", payload),
    ))
        .expect("write tar");
    let pulled = rt
        .block_on(client.fs_read(SESSION, "/vercel/sandbox/nested/file.txt", 1024))
        .expect("read")
        .expect("file exists");
    assert_eq!(pulled.as_slice(), payload);
    assert_eq!(state.lock().unwrap().file.as_slice(), payload);
    let mut tar = Vec::new();
    flate2::read::GzDecoder::new(mock.requests()[0].body.as_slice())
        .read_to_end(&mut tar)
        .unwrap();
    assert_eq!(&tar[257..263], b"ustar\0");
    mock.assert_custody(&[]);
}

#[test]
fn vercel_lifecycle_rm_removes_sandbox() {
    let (mock, state) = lifecycle_mock();
    let client = mock.client();
    let rt = vercel_mock::rt();
    rt.block_on(client.create(&serde_json::json!({"name": NAME}))).unwrap();
    rt.block_on(client.delete(NAME)).expect("rm");
    assert!(rt.block_on(client.get(NAME, false)).unwrap().is_none());
    let (inventory, _) = rt.block_on(client.list_page(None, "tg-")).unwrap();
    assert!(inventory.is_empty());
    assert!(state.lock().unwrap().deleted);
    mock.assert_custody(&[]);
}
