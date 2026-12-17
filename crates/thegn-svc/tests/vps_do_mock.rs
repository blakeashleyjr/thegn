//! Replay mock for the DigitalOcean VPS adapter — a tiny no-dependency HTTP
//! server seeded with the documented `api.digitalocean.com/v2` response shapes.
//! Exercises `VpsProvider` (kind = DigitalOcean) request encoding (paths /
//! bodies / auth) and response parsing deterministically, plus the leak-safety
//! ledger flow. Mirrors `vps_mock.rs` (Hetzner), proving the shared driver +
//! `VpsShaper` seam works unchanged for a second vendor with flat-tag scoping.
//!
//! The round-trip test sets `XDG_STATE_HOME` (legacy `THEGN_DIR`) process-wide
//! to isolate the registry; the mismatch diagnostic test does not touch registry state.
//!
//! Run: `cargo test -p thegn-svc --test vps_do_mock`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread;

use thegn_svc::provider::RemoteProvider;
use thegn_svc::vps::{VpsKind, VpsProvider, VpsSpec, controller, registry};

fn scoped_key(provider: &VpsProvider) -> registry::ScopedKey {
    let spec = provider.spec();
    registry::ScopedKey::new(
        spec.kind.as_str(),
        &thegn_svc::provider::authority_key(&spec.api_base).unwrap(),
        &provider.account().unwrap(),
        &controller::controller_id().unwrap(),
        &spec.name,
    )
    .unwrap()
}

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    body: String,
    auth: String,
}

fn start_mock() -> (String, Arc<Mutex<Vec<Recorded>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded: Arc<Mutex<Vec<Recorded>>> = Arc::new(Mutex::new(Vec::new()));
    let rec = recorded.clone();
    let instance_present = Arc::new(AtomicBool::new(true));
    let server_instance_present = instance_present.clone();
    let controller_id = controller::controller_id().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let rec = rec.clone();
            let instance_present = server_instance_present.clone();
            let controller_id = controller_id.clone();
            thread::spawn(move || handle(stream, rec, instance_present, controller_id));
        }
    });
    (format!("http://127.0.0.1:{port}/v2"), recorded)
}

fn handle(
    stream: TcpStream,
    rec: Arc<Mutex<Vec<Recorded>>>,
    instance_present: Arc<AtomicBool>,
    controller_id: String,
) {
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.is_empty() {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    let mut auth = String::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        let lower = h.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            content_length = v.trim().parse().unwrap_or(0);
        }
        if lower.starts_with("authorization:") {
            auth = h
                .split_once(':')
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_default();
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        let _ = reader.read_exact(&mut body); // best-effort: reader may have hung up
    }
    let body = String::from_utf8_lossy(&body).into_owned();
    rec.lock().unwrap().push(Recorded {
        method: method.clone(),
        path: path.clone(),
        body,
        auth,
    });

    // Seeded responses: documented DigitalOcean shapes.
    let resp = match (method.as_str(), path.as_str()) {
        ("GET", "/v2/account/keys?page=1&per_page=200") => {
            r#"{"ssh_keys":[{"id":9,"public_key":"ssh-ed25519 OTHERKEY someone"}],"meta":{"total":1}}"#.to_string()
        }
        ("POST", "/v2/account/keys") => r#"{"ssh_key":{"id":42}}"#.to_string(),
        // Created: status "new", no public network yet (skip_ready_wait bypasses
        // the poll, so create() finalizes from this).
        ("POST", "/v2/droplets") => {
            r#"{"droplet":{"id":101,"name":"tg-do-1","status":"new","created_at":"2026-07-01T12:00:00Z"}}"#.to_string()
        }
        (m, p) if m == "GET" && p.starts_with("/v2/droplets?") => {
            if instance_present.load(Ordering::Acquire) {
                format!(r#"{{"droplets":[{{"id":101,"name":"tg-do-1","status":"active","created_at":"2026-07-01T12:00:00Z","networks":{{"v4":[{{"ip_address":"10.1.0.5","type":"private"}},{{"ip_address":"203.0.113.9","type":"public"}}]}},"tags":["tg-managed","tg-host:h1","tg-ctl:{controller_id}"]}}],"meta":{{"total":1}}}}"#)
            } else {
                r#"{"droplets":[],"meta":{"total":0}}"#.to_string()
            }
        }
        ("DELETE", "/v2/droplets/101") => {
            instance_present.store(false, Ordering::Release);
            String::new()
        }
        _ => {
            let _ = writer.write_all( // best-effort: client may have disconnected
                b"HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 2\r\n\r\n{}",
            );
            return;
        }
    };
    // `connection: close`: this mock serves one request per stream, but reqwest
    // pools HTTP/1.1 connections — a reused just-closed socket flakes as an RST.
    let _ = writer.write_all( // best-effort: client may have disconnected
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{resp}",
            resp.len()
        )
        .as_bytes(),
    );
}

fn spec(api_base: &str, tmp: &std::path::Path) -> VpsSpec {
    VpsSpec {
        kind: VpsKind::DigitalOcean,
        api_base: api_base.to_string(),
        token: "mock-token".into(),
        name: "tg-do-1".into(),
        region: String::new(),
        size: String::new(),
        image: String::new(),
        max_instances: 0,
        max_lifetime_secs: 0,
        key_path: tmp.join("key"),
        pubkey:
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIgVgF3FLyN2aHUalBpkk3cMVfTgD+7TrbdfTAcSvLvB thegn"
                .into(),
        skip_ready_wait: true,
    }
}

fn assert_authorization(provider: &str, operation: &str, actual: &str, expected: &str) {
    assert!(
        actual == expected,
        "{provider} {operation}: authorization header matches configured token"
    );
}

#[test]
fn create_list_destroy_round_trip_with_ledger() {
    let tmp = tempfile::tempdir().unwrap();
    // Isolate the registry (one test per binary — no env-var race).
    unsafe { std::env::set_var("THEGN_DIR", tmp.path()) };
    unsafe { std::env::set_var("XDG_STATE_HOME", tmp.path().join("state")) };
    let (base, recorded) = start_mock();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let p = VpsProvider::new(spec(&base, tmp.path())).with_credential_ref("DIGITALOCEAN_TOKEN");

    // --- create: registers our key, posts the droplet, finalizes the ledger.
    let handle = rt.block_on(p.create()).expect("create");
    assert_eq!(
        handle.id, "tg-do-1",
        "DigitalOcean create: handle uses configured instance name"
    );
    let reqs = recorded.lock().unwrap().clone();
    let key_list = &reqs[0];
    assert_eq!(
        (key_list.method.as_str(), key_list.path.as_str()),
        ("GET", "/v2/account/keys?page=1&per_page=200"),
        "DigitalOcean SSH key lookup: request method and first-page path"
    );
    assert_authorization(
        "DigitalOcean",
        "SSH key lookup",
        &key_list.auth,
        "Bearer mock-token",
    );
    let key_create = &reqs[1];
    assert_eq!(
        key_create.method, "POST",
        "DigitalOcean SSH key registration: request method"
    );
    assert!(
        key_create.body.contains("TrbdfTAcSvLvB"),
        "DigitalOcean SSH key registration: request contains the configured public key"
    );
    let create = &reqs[2];
    assert_eq!(
        (create.method.as_str(), create.path.as_str()),
        ("POST", "/v2/droplets"),
        "DigitalOcean create: request posts a droplet"
    );
    let body: serde_json::Value = serde_json::from_str(&create.body).unwrap();
    assert_eq!(body["name"], "tg-do-1", "DigitalOcean create: droplet name");
    assert_eq!(
        body["size"], "s-1vcpu-2gb",
        "DigitalOcean create: droplet size"
    );
    assert_eq!(
        body["image"], "ubuntu-24-04-x64",
        "DigitalOcean create: image"
    );
    assert_eq!(body["region"], "nyc3", "DigitalOcean create: region");
    assert_eq!(
        body["ssh_keys"],
        serde_json::json!([42]),
        "DigitalOcean create: registered SSH key id"
    );
    // Flat tags carry the managed marker + host scoping (the reaper's filter);
    // the host tag's hash is machine-derived, so assert its shape, not a value.
    let tags = body["tags"].as_array().expect("tags array");
    assert!(
        tags.iter().any(|t| t == "tg-managed"),
        "DigitalOcean create: request includes managed tag"
    );
    assert!(
        tags.iter()
            .any(|t| t.as_str().is_some_and(|s| s.starts_with("tg-host:"))),
        "DigitalOcean create: request includes host-scoping tag"
    );
    let ud = body["user_data"].as_str().unwrap();
    assert!(
        ud.starts_with("#cloud-config"),
        "DigitalOcean create: user data is cloud-config"
    );
    assert!(
        ud.contains("get.docker.com"),
        "DigitalOcean create: stock image installs docker"
    );
    // Ledger finalized (skip_ready_wait ⇒ ip empty, state ready, id from create).
    let key = scoped_key(&p);
    let rec = registry::read_scoped_at(&registry::dir(), &key)
        .unwrap()
        .expect("scoped ledger record")
        .record;
    assert_eq!(
        rec.state, "ready",
        "DigitalOcean create: ledger reaches ready state"
    );
    assert_eq!(
        rec.provider, "digitalocean",
        "DigitalOcean create: ledger records provider"
    );
    assert_eq!(
        rec.instance_id, "101",
        "DigitalOcean create: ledger stores provider instance id"
    );

    // --- list: single-tag server-side filter.
    let names = rt.block_on(p.list()).expect("list");
    assert_eq!(
        names,
        vec!["tg-do-1"],
        "DigitalOcean list: returns managed droplet name"
    );
    let last = recorded.lock().unwrap().last().unwrap().clone();
    assert!(
        last.path.contains("tag_name=tg-managed"),
        "DigitalOcean list: request is filtered by the managed tag"
    );
    assert!(
        last.path.contains("per_page=200") && last.path.contains("page=1"),
        "DigitalOcean list: request selects the first paginated page"
    );

    // --- resolve_ip falls back to the API (ledger ip empty), reads the PUBLIC
    // v4 address, and persists it.
    let ip = rt.block_on(p.resolve_ip("tg-do-1")).expect("ip");
    assert_eq!(
        ip, "203.0.113.9",
        "DigitalOcean resolve_ip: returns public IPv4 address"
    );
    assert_eq!(
        registry::read_scoped_at(&registry::dir(), &key)
            .unwrap()
            .unwrap()
            .record
            .ip,
        "203.0.113.9",
        "DigitalOcean resolve_ip: persists public IPv4 address"
    );

    // --- destroy: DELETE by the vendor id from the ledger; ledger cleared.
    rt.block_on(p.destroy("tg-do-1")).expect("destroy");
    // destroy re-lists the inventory after the DELETE to prove the instance is gone.
    let requests = recorded.lock().unwrap().clone();
    let delete_at = requests
        .iter()
        .rposition(|r| r.method == "DELETE" && r.path == "/v2/droplets/101")
        .expect("destroy sent DELETE /v2/droplets/101");
    assert!(
        requests[delete_at + 1..].iter().any(|r| r.method == "GET"),
        "DigitalOcean destroy: confirms absence with a list after DELETE"
    );
    assert!(
        registry::read_scoped_at(&registry::dir(), &key).unwrap().is_none(),
        "DigitalOcean destroy: clears the ledger row"
    );

    // --- destroy of an unknown name is idempotent.
    rt.block_on(p.destroy("never-existed"))
        .expect("idempotent destroy");
}

#[test]
fn authorization_mismatch_diagnostic_redacts_values() {
    let actual = "synthetic-actual-secret-sentinel";
    let expected = "synthetic-expected-secret-sentinel";
    let failure = std::panic::catch_unwind(|| {
        assert_authorization("DigitalOcean", "SSH key lookup", actual, expected);
    })
    .expect_err("deliberately mismatched fixture authorization must fail");
    let message = failure
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| failure.downcast_ref::<&str>().copied())
        .expect("assertion panic has a text payload");

    assert!(
        message.contains("DigitalOcean SSH key lookup"),
        "authorization mismatch diagnostic identifies provider operation"
    );
    assert!(
        !message.contains(actual) && !message.contains(expected),
        "authorization mismatch diagnostic omits both authorization values"
    );
}
