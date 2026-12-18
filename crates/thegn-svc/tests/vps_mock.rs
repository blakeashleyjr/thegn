//! Replay mock for the Hetzner VPS provider — a tiny no-dependency HTTP server
//! seeded with the documented `api.hetzner.cloud/v1` response shapes. Exercises
//! `VpsProvider` request encoding (paths / bodies / auth) and response parsing
//! deterministically, plus the leak-safety ledger flow (intent → ready →
//! removed-on-destroy). Mirrors `sprites_mock.rs`.
//!
//! The round-trip test sets `XDG_STATE_HOME` (legacy `THEGN_DIR`) process-wide
//! to isolate the registry; the mismatch diagnostic test does not touch registry state.
//!
//! Run: `cargo test -p thegn-svc --test vps_mock`.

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
    (format!("http://127.0.0.1:{port}/v1"), recorded)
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

    // Seeded responses: documented Hetzner shapes.
    let resp = match (method.as_str(), path.as_str()) {
        ("GET", "/v1/ssh_keys?page=1&per_page=50") => {
            r#"{"ssh_keys":[{"id":9,"public_key":"ssh-ed25519 OTHERKEY someone"}],"meta":{"pagination":{"page":1,"per_page":50,"previous_page":null,"next_page":null,"last_page":1,"total_entries":1}}}"#.to_string()
        }
        ("POST", "/v1/ssh_keys") => r#"{"ssh_key":{"id":42}}"#.to_string(),
        ("POST", "/v1/servers") => {
            // Created: booting, no ip yet — but the test sets skip_ready_wait
            // so this is what create() returns from.
            r#"{"server":{"id":101,"name":"tg-mock-1","status":"initializing","created":"2026-07-01T12:00:00+00:00"}}"#.to_string()
        }
        (m, p) if m == "GET" && p.starts_with("/v1/servers?") => {
            if instance_present.load(Ordering::Acquire) {
                format!(r#"{{"servers":[{{"id":101,"name":"tg-mock-1","status":"running","created":"2026-07-01T12:00:00+00:00","public_net":{{"ipv4":{{"ip":"203.0.113.9"}}}},"labels":{{"managed-by":"thegn","tg-host":"h1","tg-ctl":"{controller_id}"}}}}],"meta":{{"pagination":{{"page":1,"per_page":50,"previous_page":null,"next_page":null,"last_page":1,"total_entries":1}}}}}}"#)
            } else {
                r#"{"servers":[],"meta":{"pagination":{"page":1,"per_page":50,"previous_page":null,"next_page":null,"last_page":1,"total_entries":0}}}"#.to_string()
            }
        }
        ("DELETE", "/v1/servers/101") => {
            instance_present.store(false, Ordering::Release);
            r#"{}"#.to_string()
        }
        _ => {
            let _ = writer.write_all( // best-effort: client may have disconnected
                b"HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 2\r\n\r\n{}",
            );
            return;
        }
    };
    // `connection: close` matters: this mock serves ONE request per stream,
    // but reqwest pools HTTP/1.1 connections by default — a reused
    // just-closed socket surfaces as a flaky "error sending request" RST.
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
        kind: VpsKind::Hetzner,
        api_base: api_base.to_string(),
        token: "mock-token".into(),
        name: "tg-mock-1".into(),
        region: String::new(),
        size: String::new(),
        image: String::new(),
        max_instances: 0,
        max_lifetime_secs: 0,
        key_path: tmp.join("key"),
        pubkey: TEST_PUBKEY.into(),
        skip_ready_wait: true,
    }
}

fn assert_authorization(provider: &str, operation: &str, actual: &str, expected: &str) {
    assert!(
        actual == expected,
        "{provider} {operation}: authorization header matches configured token"
    );
}

/// A structurally valid (throwaway) ed25519 public key.
const TEST_PUBKEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIgVgF3FLyN2aHUalBpkk3cMVfTgD+7TrbdfTAcSvLvB thegn";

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

    // Drive the actual create boundary for every malformed local input
    // category. Admission must happen before ensure_ssh_key (so no SSH-key
    // lookup or registration), any registry read/write, or any HTTP request.
    let over_name = "n".repeat(64);
    type Mutation = Box<dyn Fn(&mut VpsSpec)>;
    let cases: Vec<(&str, Mutation)> = vec![
        (
            "snapshot-text",
            Box::new(|s| s.image = "snapshot:not-numeric".into()),
        ),
        ("snapshot-zero", Box::new(|s| s.image = "snapshot:0".into())),
        (
            "image-prefix",
            Box::new(|s| s.image = "image:ubuntu-24.04".into()),
        ),
        ("image-slash", Box::new(|s| s.image = "ubuntu/24.04".into())),
        (
            "endpoint-userinfo",
            Box::new(|s| s.api_base = "https://user:token@example.invalid/v1".into()),
        ),
        (
            "endpoint-fragment",
            Box::new(|s| s.api_base = "https://example.invalid/v1#x".into()),
        ),
        (
            "endpoint-percent-host",
            Box::new(|s| s.api_base = "http://ex%41mple.com/v1".into()),
        ),
        (
            "name-space",
            Box::new(|s| s.name = " tg-vps-invalid ".into()),
        ),
        ("name-query", Box::new(|s| s.name = "tg-vps?x".into())),
        ("name-long", Box::new(move |s| s.name = over_name.clone())),
        ("region", Box::new(|s| s.region = "FSN1".into())),
        ("size", Box::new(|s| s.size = "cx23/../x".into())),
        ("cap", Box::new(|s| s.max_instances = 257)),
        ("lifetime", Box::new(|s| s.max_lifetime_secs = u64::MAX)),
        (
            "key-shape",
            Box::new(|s| s.pubkey = "not-a-public-key".into()),
        ),
        (
            "key-blob",
            Box::new(|s| s.pubkey = "ssh-ed25519 MOCKKEY thegn".into()),
        ),
        (
            "key-path",
            Box::new(|s| s.key_path = std::path::PathBuf::new()),
        ),
    ];
    for (label, mutate) in &cases {
        let mut bad = spec(&base, tmp.path());
        bad.name = format!("tg-vps-invalid-{label}");
        mutate(&mut bad);
        let ledger_key = bad.name.clone();
        let error = rt
            .block_on(VpsProvider::new(bad).create())
            .expect_err("invalid spec must be rejected locally");
        let rendered = format!("{error:#} {error:?}");
        assert!(
            !rendered.contains("token@"),
            "Hetzner invalid {label}: endpoint userinfo is redacted"
        );
        assert!(
            recorded.lock().unwrap().is_empty(),
            "Hetzner invalid {label}: rejected input made no request (including SSH-key lookup)"
        );
        assert!(
            registry::read(&ledger_key).is_none() && registry::list().is_empty(),
            "Hetzner invalid {label}: rejected input wrote no ledger row"
        );
    }

    let p = VpsProvider::new(spec(&base, tmp.path())).with_credential_ref("HCLOUD_TOKEN");

    // --- create: registers our key (the listed one differs), posts the server,
    // and finalizes the ledger record.
    let handle = rt.block_on(p.create()).expect("create");
    assert_eq!(
        handle.id, "tg-mock-1",
        "Hetzner create: handle uses configured instance name"
    );
    let reqs = recorded.lock().unwrap().clone();
    let key_list = &reqs[0];
    assert_eq!(
        (key_list.method.as_str(), key_list.path.as_str()),
        ("GET", "/v1/ssh_keys?page=1&per_page=50"),
        "Hetzner SSH key lookup: request method and first-page path"
    );
    assert_authorization(
        "Hetzner",
        "SSH key lookup",
        &key_list.auth,
        "Bearer mock-token",
    );
    let key_create = reqs
        .iter()
        .find(|request| request.method == "POST" && request.path == "/v1/ssh_keys")
        .expect("SSH key registration request");
    assert!(
        key_create.body.contains("TrbdfTAcSvLvB"),
        "Hetzner SSH key registration: request contains the configured public key"
    );
    assert!(
        key_create
            .body
            .contains("thegn-managed-2e1ad7181aa2e3d23c0e200ac43abb55"),
        "Hetzner SSH key registration: request uses the managed key name"
    );
    let create = &reqs[2];
    assert_eq!(
        (create.method.as_str(), create.path.as_str()),
        ("POST", "/v1/servers"),
        "Hetzner create: request posts a server"
    );
    let body: serde_json::Value = serde_json::from_str(&create.body).unwrap();
    assert_eq!(body["name"], "tg-mock-1", "Hetzner create: server name");
    assert_eq!(body["server_type"], "cx23", "Hetzner create: server type");
    assert_eq!(body["image"], "ubuntu-24.04", "Hetzner create: image");
    assert_eq!(
        body["ssh_keys"],
        serde_json::json!([42]),
        "Hetzner create: registered SSH key id"
    );
    assert_eq!(
        body["labels"]["managed-by"], "thegn",
        "Hetzner create: ownership label"
    );
    let ud = body["user_data"].as_str().unwrap();
    assert!(
        ud.starts_with("#cloud-config"),
        "Hetzner create: user data is cloud-config"
    );
    assert!(
        ud.contains("get.docker.com"),
        "Hetzner create: stock image installs docker"
    );
    // Ledger finalized (skip_ready_wait ⇒ ip empty, but state is ready).
    let key = scoped_key(&p);
    let rec = registry::read_scoped_at(&registry::dir(), &key)
        .unwrap()
        .expect("scoped ledger record")
        .record;
    assert_eq!(
        rec.state, "ready",
        "Hetzner create: ledger reaches ready state"
    );
    assert_eq!(
        rec.instance_id, "101",
        "Hetzner create: ledger stores provider instance id"
    );

    // --- list: label-filtered server-side.
    let names = rt.block_on(p.list()).expect("list");
    assert_eq!(
        names,
        vec!["tg-mock-1"],
        "Hetzner list: returns managed instance name"
    );
    let last = recorded.lock().unwrap().last().unwrap().clone();
    assert!(
        last.path.contains("label_selector=managed-by%3Dthegn"),
        "Hetzner list: request is filtered by the managed label"
    );
    assert!(
        last.path.contains("per_page=50") && last.path.contains("page=1"),
        "Hetzner list: request selects the first paginated page"
    );

    // --- resolve_ip falls back to the API when the ledger has no ip yet, and
    // persists what it finds.
    let ip = rt.block_on(p.resolve_ip("tg-mock-1")).expect("ip");
    assert_eq!(
        ip, "203.0.113.9",
        "Hetzner resolve_ip: returns public IPv4 address"
    );
    assert_eq!(
        registry::read_scoped_at(&registry::dir(), &key)
            .unwrap()
            .unwrap()
            .record
            .ip,
        "203.0.113.9",
        "Hetzner resolve_ip: persists public IPv4 address"
    );

    // --- destroy: DELETE by the vendor id from the ledger; ledger cleared.
    rt.block_on(p.destroy("tg-mock-1")).expect("destroy");
    // destroy re-lists the inventory after the DELETE to prove the instance is gone.
    let requests = recorded.lock().unwrap().clone();
    let delete_at = requests
        .iter()
        .rposition(|r| r.method == "DELETE" && r.path == "/v1/servers/101")
        .expect("destroy sent DELETE /v1/servers/101");
    assert!(
        requests[delete_at + 1..].iter().any(|r| r.method == "GET"),
        "Hetzner destroy: confirms absence with a list after DELETE"
    );
    assert!(
        registry::read_scoped_at(&registry::dir(), &key).unwrap().is_none(),
        "Hetzner destroy: clears the ledger row"
    );

    // --- destroy of an unknown name is idempotent (no instance, no error).
    rt.block_on(p.destroy("never-existed"))
        .expect("idempotent destroy");
}

#[test]
fn authorization_mismatch_diagnostic_redacts_values() {
    let actual = "synthetic-actual-secret-sentinel";
    let expected = "synthetic-expected-secret-sentinel";
    let failure = std::panic::catch_unwind(|| {
        assert_authorization("Hetzner", "SSH key lookup", actual, expected);
    })
    .expect_err("deliberately mismatched fixture authorization must fail");
    let message = failure
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| failure.downcast_ref::<&str>().copied())
        .expect("assertion panic has a text payload");

    assert!(
        message.contains("Hetzner SSH key lookup"),
        "authorization mismatch diagnostic identifies provider operation"
    );
    assert!(
        !message.contains(actual) && !message.contains(expected),
        "authorization mismatch diagnostic omits both authorization values"
    );
}
