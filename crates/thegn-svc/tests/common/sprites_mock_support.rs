//! Replay mock for the Sprites provider — a tiny **no-dependency** HTTP server
//! seeded with the EXACT responses the live `api.sprites.dev` v1 API returned
//! during development. It exercises `SpritesProvider` for both **request
//! encoding** (method / path / query / body) and **response parsing** against
//! real bytes, deterministically (no token, no network, no cost). The fixtures
//! were captured live; this locks in the corrections found there (fs `PUT` +
//! query-param path, checkpoint `POST /checkpoint` singular + NDJSON stream).
//!
//! Run: `cargo test -p thegn-svc --test sprites_mock`.

// Each integration test compiles this shared module independently, so helpers
// and recorded fields used by one test target can be unused in the other.
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use thegn_svc::provider::SpritesProvider;
use thegn_svc::sprites::ledger::OwnerScope;

/// A fixed ownership scope for the mock (never the host's real controller id).
pub fn scope() -> OwnerScope {
    OwnerScope {
        owner: "ctl-sprites-mock".into(),
        account: "acct1-sprites-mock".into(),
    }
}

/// A provider that may create and destroy: scoped, with a private ledger
/// directory (the returned guard keeps it alive) so no test touches the real
/// state directory.
pub fn scoped(base: &str, name: &str) -> (SpritesProvider, tempfile::TempDir) {
    let ledger = tempfile::tempdir().unwrap();
    let provider = SpritesProvider::new(base, "tok", name)
        .with_scope(scope())
        .with_ledger_dir(ledger.path().to_path_buf());
    (provider, ledger)
}

/// Lifecycle provider isolated from both ambient proxies and the user's state.
pub fn lifecycle_scoped(
    base: &str,
    name: &str,
) -> (
    SpritesProvider,
    tempfile::TempDir,
    tempfile::TempDir,
    thegn_core::testenv::EnvGuard,
) {
    let state = tempfile::tempdir().unwrap();
    let state_path = state.path().to_string_lossy().into_owned();
    let env = thegn_core::testenv::EnvGuard::mutate_pairs(&[
        ("HOME", Some(&state_path)),
        ("XDG_STATE_HOME", Some(&state_path)),
        ("HTTP_PROXY", None),
        ("HTTPS_PROXY", None),
        ("ALL_PROXY", None),
        ("http_proxy", None),
        ("https_proxy", None),
        ("all_proxy", None),
    ]);
    let ledger = tempfile::tempdir().unwrap();
    let provider = SpritesProvider::new(base, "tok", name)
        .with_scope(scope())
        .with_ledger_dir(ledger.path().to_path_buf());
    (provider, ledger, state, env)
}

/// A tiny stateful fs the mock serves so `/fs/write` → `/fs/read` round-trips
/// (needed for SHA-256 verification in `ensure_executable`). Paths are decoded
/// from the query string so exec commands and fs requests address the same file.
type FsState = Arc<Mutex<HashMap<String, Vec<u8>>>>;

#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    /// Request target including the query string.
    pub path: String,
    pub body: Vec<u8>,
    pub auth: String,
    pub sprites_api_version: Option<String>,
}

pub struct Mock {
    pub base_url: String,
    pub recorded: Arc<Mutex<Vec<Recorded>>>,
    pub inventory: Arc<Mutex<Vec<String>>>,
}

pub fn start_mock() -> Mock {
    start_mock_with_options(false, false)
}

pub fn start_lifecycle_mock() -> Mock {
    start_mock_with_options(false, true)
}

pub(super) fn start_mock_with_restore_error(restore_error: bool) -> Mock {
    start_mock_with_options(restore_error, false)
}

fn start_mock_with_options(restore_error: bool, empty_inventory: bool) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let inventory = Arc::new(Mutex::new(if empty_inventory {
        Vec::new()
    } else {
        vec!["tgtest1".to_owned()]
    }));
    let fs: FsState = Arc::new(Mutex::new(HashMap::new()));
    let rec = recorded.clone();
    let sprites = inventory.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let rec = rec.clone();
            let sprites = sprites.clone();
            let fs = fs.clone();
            thread::spawn(move || handle(stream, rec, fs, sprites, restore_error));
        }
    });
    Mock {
        base_url: format!("http://127.0.0.1:{port}/v1"),
        recorded,
        inventory,
    }
}

/// The decoded value of the `path=` query param, if present.
pub(super) fn query_path(target: &str) -> Option<String> {
    let q = target.split_once('?')?.1;
    url::form_urlencoded::parse(q.as_bytes())
        .find_map(|(key, value)| (key == "path").then(|| value.into_owned()))
}

pub(super) fn handle(
    stream: TcpStream,
    rec: Arc<Mutex<Vec<Recorded>>>,
    fs: FsState,
    inventory: Arc<Mutex<Vec<String>>>,
    restore_error: bool,
) {
    // Request line.
    let mut line = String::new();
    let mut stream = stream;
    if read_line(&mut stream, &mut line).is_none() {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    // Headers.
    let mut content_length = 0usize;
    let mut auth = String::new();
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if read_line(&mut stream, &mut h).is_none() {
            break;
        }
        let t = h.trim_end();
        if t.is_empty() {
            break;
        }
        let lower = t.to_ascii_lowercase();
        if let Some((name, value)) = t.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
        if let Some(v) = lower.strip_prefix("content-length:") {
            content_length = v.trim().parse().unwrap_or(0);
        }
        if let Some(v) = lower.strip_prefix("authorization:") {
            auth = t[t.len() - v.trim().len()..].to_string();
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 && stream.read_exact(&mut body).is_err() {
        return;
    }
    rec.lock().unwrap().push(Recorded {
        method: method.clone(),
        path: path.clone(),
        body: body.clone(),
        auth,
        sprites_api_version: headers.get("sprites-api-version").cloned(),
    });
    if method == "GET" && (path.contains("/exec?") || path.contains("/exec/")) {
        handle_exec_websocket(stream, &headers, &path, &fs);
        return;
    }
    // Stateful fs: writes store by the `path=` query, reads serve them back (404
    // when absent). Everything else falls to the recorded-response router.
    let (status, ctype, resp) = if method == "PUT" && path.contains("/fs/write") {
        if let Some(k) = query_path(&path) {
            fs.lock().unwrap().insert(k, body);
        }
        (
            "200 OK",
            "application/json",
            br#"{"path":"x","size":0,"mode":"644"}"#.to_vec(),
        )
    } else if method == "GET" && path.contains("/fs/read") {
        match query_path(&path).and_then(|k| fs.lock().unwrap().get(&k).cloned()) {
            Some(b) => ("200 OK", "application/octet-stream", b),
            None => ("404 Not Found", "text/plain", b"missing".to_vec()),
        }
    } else if method == "POST" && path.split('?').next() == Some("/v1/sprites") {
        // Echo the requested name, as the real API does: create refuses any other.
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        let name = value
            .get("name")
            .and_then(|name| name.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| "tgtest1".to_owned());
        let mut sprites = inventory.lock().unwrap();
        if !sprites.contains(&name) {
            sprites.push(name.clone());
        }
        drop(sprites);
        let backend = if headers.contains_key("sprites-api-version") {
            r#", "backend":"sprites_2""#
        } else {
            ""
        };
        (
            "200 OK",
            "application/json",
            format!(
                r#"{{"id":"sprite-abc","name":"{name}","status":"cold","url":"https://x.sprites.app"{backend}}}"#
            )
            .into_bytes(),
        )
    } else if method == "DELETE"
        && path.starts_with("/v1/sprites/")
        && !path.trim_start_matches("/v1/sprites/").contains('/')
    {
        let name = path.trim_start_matches("/v1/sprites/");
        inventory.lock().unwrap().retain(|sprite| sprite != name);
        ("204 No Content", "text/plain", Vec::new())
    } else if method == "POST" && path.ends_with("/exec") {
        (
            "200 OK",
            "application/x-ndjson",
            b"{\"type\":\"exec_status\",\"status\":\"running\"}\n{\"type\":\"stdout\",\"data\":\"v2 output\\n\"}\n{\"type\":\"exec\",\"exit_status\":7}\n".to_vec(),
        )
    } else {
        route(&method, &path, restore_error, &inventory)
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp.len()
    );
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    if let Err(error) = stream.write_all(&resp) {
        tracing::debug!(%error, "Sprites mock response write failed");
    }
}

/// Read a single CRLF-terminated line from the reader (byte at a time — the
/// bodies are binary, so we can't wrap the whole stream in line-buffered text).
pub(super) fn read_line(reader: &mut TcpStream, out: &mut String) -> Option<()> {
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return if out.is_empty() { None } else { Some(()) },
            Ok(_) => {
                out.push(byte[0] as char);
                if byte[0] == b'\n' {
                    return Some(());
                }
            }
            Err(_) => return None,
        }
    }
}

/// Complete the Sprites exec WebSocket handshake and emulate the install shell
/// steps and `mv -f --` used to publish a staged executable. The stdout frame,
/// the single-byte exit frame `[0x03, code]`, then a close.
pub(super) fn handle_exec_websocket(
    mut stream: TcpStream,
    headers: &HashMap<String, String>,
    target: &str,
    fs: &FsState,
) {
    let exec_path = target.split('?').next().unwrap_or(target);
    if exec_path != "/v1/sprites/tgtest1/exec" && exec_path != "/v1/sprites/tgtest1/exec/1847" {
        return;
    }
    let Some(key) = headers.get("sec-websocket-key") else {
        return;
    };
    let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if stream.write_all(response.as_bytes()).is_err() {
        return;
    }

    use tokio_tungstenite::tungstenite::protocol::{Role, WebSocket};
    let mut socket = WebSocket::from_raw_socket(stream, Role::Server, None);
    if exec_path == "/v1/sprites/tgtest1/exec" {
        let info = r#"{"type":"session_info","session_id":"1847","tty":false}"#;
        if socket
            .send(tokio_tungstenite::tungstenite::Message::Text(info.into()))
            .is_err()
        {
            return;
        }
    }
    let args: Vec<String> = target
        .split_once('?')
        .map(|(_, query)| {
            url::form_urlencoded::parse(query.as_bytes())
                .filter_map(|(key, value)| (key == "cmd").then(|| value.into_owned()))
                .collect()
        })
        .unwrap_or_default();
    let (code, output) = if args.len() >= 4 && args[0] == "/bin/sh" && args[1] == "-c" {
        match args[3].as_str() {
            "thegn-install-lease" | "thegn-install-release" => (0, String::new()),
            "thegn-install-preserve" if args.len() >= 6 => {
                let previous = args[5].clone();
                let bytes = {
                    let files = fs.lock().unwrap();
                    files.get(&args[4]).cloned()
                };
                let mut files = fs.lock().unwrap();
                files.remove(&previous);
                if let Some(bytes) = bytes {
                    files.insert(previous, bytes);
                }
                (0, String::new())
            }
            "thegn-install-publish" if args.len() >= 6 => {
                let stage = &args[4];
                let destination = &args[5];
                let mut files = fs.lock().unwrap();
                match files.remove(stage) {
                    Some(bytes) => {
                        files.insert(destination.clone(), bytes);
                        (0, String::new())
                    }
                    None => (1, "missing staging file".to_string()),
                }
            }
            "thegn-install-restore" if args.len() >= 6 => {
                let mut files = fs.lock().unwrap();
                match files.remove(&args[5]) {
                    Some(bytes) => {
                        files.insert(args[4].clone(), bytes);
                    }
                    None => {
                        files.remove(&args[4]);
                    }
                }
                (0, String::new())
            }
            "thegn-install-cleanup" if args.len() >= 5 => {
                fs.lock().unwrap().remove(&args[4]);
                (0, String::new())
            }
            _ => (1, format!("unexpected install command: {args:?}")),
        }
    } else if args.len() == 5 && args[0] == "mv" && args[1] == "-f" && args[2] == "--" {
        let stage = &args[3];
        let destination = &args[4];
        let mut files = fs.lock().unwrap();
        match files.remove(stage) {
            Some(bytes) => {
                files.insert(destination.clone(), bytes);
                (0, String::new())
            }
            None => (1, "missing staging file".to_string()),
        }
    } else if target.contains("/exec/")
        || (args.len() == 1 && (args[0] == "true" || args[0] == "/bin/true"))
    {
        (0, String::new())
    } else {
        (1, format!("unexpected exec command: {args:?}"))
    };
    if exec_path == "/v1/sprites/tgtest1/exec/1847" {
        let frame = b"reattached\n".to_vec();
        if socket
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                frame.into(),
            ))
            .is_err()
        {
            return;
        }
        if socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"type":"exit","exit_code":0}"#.into(),
            ))
            .is_err()
        {
            return;
        }
        if socket.close(None).is_err() {
            return;
        }
        socket.flush().unwrap_or_default();
        // Drain the client's close handshake before dropping the TCP stream.
        // Closing with unread client data can make Linux send an RST and discard
        // the replay frames that were just written.
        if socket
            .get_ref()
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .is_err()
        {
            return;
        }
        while socket.read().is_ok() {}
        return;
    }
    if !output.is_empty() {
        let mut frame = vec![1];
        frame.extend_from_slice(output.as_bytes());
        if socket
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                frame.into(),
            ))
            .is_err()
        {
            return;
        }
    }
    let exit = vec![0x03, code as u8];
    if socket
        .send(tokio_tungstenite::tungstenite::Message::Binary(exit.into()))
        .is_err()
    {
        return;
    }
    if socket.close(None).is_err() {
        return;
    }
    socket.flush().unwrap_or_default(); // best-effort: test mock: the client may already have hung up
    // The client sends an initial Ping before reading exec frames, and can
    // still send stdin EOF and its close response after receiving the exit.
    // Drain that traffic so dropping the socket does not produce a TCP reset
    // that races the provider's frame reader.
    if socket
        .get_ref()
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .is_err()
    {
        return;
    }
    while socket.read().is_ok() {}
}

/// The recorded real responses, keyed by (method, path-without-query).
pub(super) fn route(
    method: &str,
    target: &str,
    restore_error: bool,
    inventory: &Arc<Mutex<Vec<String>>>,
) -> (&'static str, &'static str, Vec<u8>) {
    let path = target.split('?').next().unwrap_or(target);
    let json = "application/json";
    if method == "GET"
        && let Some(name) = path.strip_prefix("/v1/sprites/")
        && !name.contains('/')
    {
        let exists = inventory
            .lock()
            .unwrap()
            .iter()
            .any(|sprite| sprite == name);
        return if exists {
            (
                "200 OK",
                json,
                format!(r#"{{"id":"{name}","name":"{name}","status":"warm"}}"#).into_bytes(),
            )
        } else {
            ("404 Not Found", "text/plain", b"missing".to_vec())
        };
    }
    match (method, path) {
        ("POST", "/v1/sprites") => (
            "200 OK",
            json,
            br#"{"id":"sprite-abc","name":"tgtest1","status":"cold","url":"https://x.sprites.app"}"#
                .to_vec(),
        ),
        ("GET", "/v1/sprites") => (
            "200 OK",
            json,
            serde_json::json!({
                "name": "build-host-1",
                "sprites": inventory
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|name| serde_json::json!({"id": name, "name": name, "status": "warm"}))
                    .collect::<Vec<_>>(),
                "has_more": false
            })
            .to_string()
            .into_bytes(),
        ),
        ("GET", "/v1/sprites/tgtest1/policy/network") => (
            "200 OK",
            json,
            br#"{"rules":[{"domain":"github.com","action":"allow"},{"domain":"*","action":"deny"}]}"#
                .to_vec(),
        ),
        ("POST", "/v1/sprites/tgtest1/policy/network") => ("204 No Content", "text/plain", vec![]),
        ("PUT", "/v1/sprites/tgtest1/fs/write") => (
            "200 OK",
            json,
            br#"{"path":"/workspace/a.txt","size":5,"mode":"644"}"#.to_vec(),
        ),
        ("GET", "/v1/sprites/tgtest1/fs/read") => {
            ("200 OK", "application/octet-stream", b"hello".to_vec())
        }
        ("GET", "/v1/sprites/tgtest1/fs/list") => (
            "200 OK",
            json,
            br#"{"path":"/workspace","entries":[{"name":"a.txt","path":"/workspace/a.txt","type":"file","size":5,"mode":"644","isDir":false}],"count":1}"#
                .to_vec(),
        ),
        ("DELETE", "/v1/sprites/tgtest1/fs/delete") => (
            // UNVERIFIED which form the server honours; the handler records and
            // accepts both the legacy query and documented JSON body.
            "200 OK",
            json,
            br#"{"deleted":[],"count":0}"#.to_vec(),
        ),
        ("POST", "/v1/sprites/tgtest1/checkpoint") => (
            "200 OK",
            "application/x-ndjson",
            b"{\"type\":\"info\",\"data\":\"Creating checkpoint...\"}\n{\"type\":\"info\",\"data\":\"  ID: v1\"}\n{\"type\":\"complete\",\"data\":\"Checkpoint v1 created successfully\"}\n".to_vec(),
        ),
        ("GET", "/v1/sprites/tgtest1/checkpoints") => (
            "200 OK",
            json,
            br#"[{"id":"Current","create_time":"2026-06-27T05:08:24Z","is_auto":false},{"id":"v1","create_time":"2026-06-27T05:19:29Z","is_auto":false}]"#
                .to_vec(),
        ),
        ("GET", "/v1/sprites/tgtest1/checkpoints/bad") => (
            "200 OK",
            json,
            br#"{"id":"bad","create_time":"t","health":"mount_failed"}"#.to_vec(),
        ),
        ("GET", "/v1/sprites/tgtest1/checkpoints/v1") => (
            "200 OK",
            json,
            br#"{"id":"v1","create_time":"t"}"#.to_vec(),
        ),
        ("POST", "/v1/sprites/tgtest1/checkpoints/v1/restore") if restore_error => (
            "200 OK",
            "application/x-ndjson",
            br#"{"type":"error","error":"boom","time":"t"}
"#.to_vec(),
        ),
        ("POST", "/v1/sprites/tgtest1/checkpoints/v1/restore") => (
            "200 OK",
            "application/x-ndjson",
            b"{\"type\":\"complete\",\"data\":\"Restored\"}\n".to_vec(),
        ),
        _ => (
            "404 Not Found",
            "text/plain",
            format!("no route {method} {path}").into_bytes(),
        ),
    }
}

pub fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Runtime::new().unwrap()
}
