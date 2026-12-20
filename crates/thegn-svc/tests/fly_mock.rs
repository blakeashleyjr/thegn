//! Replay mock for the Fly.io provider **control plane** — a tiny no-dependency
//! HTTP server seeded with the documented `api.machines.dev/v1` + `api.fly.io`
//! GraphQL shapes. Exercises `FlyProvider` create (app-exists → allocate a
//! dedicated IPv4 → create the sshd machine) → list (ledger) → destroy (delete
//! the app), request encoding, and the leak-safety ledger. Mirrors `vps_mock`.
//!
//! Scope: control plane only (skip_ready_wait bypasses the ssh reachability
//! wait). The ssh data path is proven by `fly_live` against a real org.
//!
//! Run: `cargo test -p thegn-svc --test fly_mock`.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use thegn_svc::fly::{FlyProvider, FlySpec, IrohInject};
use thegn_svc::provider::RemoteProvider;
use thegn_svc::vps::registry;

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
    let base = format!("http://127.0.0.1:{port}");
    let authority = thegn_svc::provider::authority_key(&format!("{base}/v1")).unwrap();
    let account = registry::account_fingerprint("fly", &authority, "mock-token");
    let recorded: Arc<Mutex<Vec<Recorded>>> = Arc::new(Mutex::new(Vec::new()));
    let deleted = Arc::new(Mutex::new(HashSet::new()));
    let rec = recorded.clone();
    let deleted_server = deleted.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let rec = rec.clone();
            let deleted = deleted_server.clone();
            let account = account.clone();
            thread::spawn(move || handle(stream, rec, deleted, account));
        }
    });
    (base, recorded)
}

fn handle(
    stream: TcpStream,
    rec: Arc<Mutex<Vec<Recorded>>>,
    deleted: Arc<Mutex<HashSet<String>>>,
    account: String,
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
        body: body.clone(),
        auth,
    });

    let managed = r#"{"managed-by":"thegn","tg-host":"h1"}"#;
    let controller = thegn_svc::vps::controller::controller_id().unwrap();
    let resp = if path == "/graphql" {
        // Two GraphQL calls: app_ips (no v4 yet) then allocate (returns the IP).
        if body.contains("allocateIpAddress") {
            r#"{"data":{"allocateIpAddress":{"ipAddress":{"id":"ip_x","address":"137.0.0.99","type":"v4"}}}}"#.to_string()
        } else {
            r#"{"data":{"app":{"ipAddresses":{"nodes":[]}}}}"#.to_string()
        }
    } else if method == "GET" && path.starts_with("/v1/apps/") && !path.contains("/machines") {
        // The app of a sandbox this test never created is absent remotely, so
        // destroying it with no scoped ownership row is an idempotent no-op.
        let never_created =
            path == format!("/v1/apps/{}", thegn_svc::fly::app_name("never-existed"));
        if never_created || deleted.lock().unwrap().contains(&path) {
            let _ = writer.write_all(
                b"HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 2\r\n\r\n{}",
            );
            return;
        }
        // ensure_app: the app already exists.
        r#"{"name":"tg-app","status":"deployed"}"#.to_string()
    } else if method == "GET" && path.contains("/machines") {
        format!(
            r#"[{{"id":"90810","name":"tg-fly-1","state":"started","config":{{"metadata":{{"managed-by":"thegn","tg-host":"h1","{}":"{}","tg-account":"{}"}}}}}}]"#,
            thegn_svc::vps::CONTROLLER_KEY,
            controller,
            account
        )
    } else if method == "POST" && path.ends_with("/machines") {
        format!(
            r#"{{"id":"90810","name":"tg-fly-1","state":"created","config":{{"metadata":{managed}}}}}"#
        )
    } else if method == "DELETE" && path.starts_with("/v1/apps/") {
        deleted.lock().unwrap().insert(path.clone());
        r#"{"ok":true}"#.to_string()
    } else {
        let _ = writer.write_all(
            // best-effort: client may have disconnected
            b"HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 2\r\n\r\n{}",
        );
        return;
    };
    let _ = writer.write_all( // best-effort: client may have disconnected
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{resp}",
            resp.len()
        )
        .as_bytes(),
    );
}

fn spec(base: &str, tmp: &std::path::Path) -> FlySpec {
    FlySpec {
        api_base: format!("{base}/v1"),
        graphql_url: format!("{base}/graphql"),
        token: "mock-token".into(),
        org_slug: String::new(),
        name: "tg-fly-1".into(),
        region: String::new(),
        size: String::new(),
        image: String::new(),
        max_instances: 0,
        max_lifetime_secs: 0,
        key_path: tmp.join("key"),
        pubkey: TEST_PUBKEY.into(),
        iroh: None,
        skip_ready_wait: true,
    }
}

/// A structurally valid (throwaway) ed25519 public key.
const TEST_PUBKEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIgVgF3FLyN2aHUalBpkk3cMVfTgD+7TrbdfTAcSvLvB thegn";

fn scoped_key(base: &str, name: &str, credential: &str) -> registry::ScopedKey {
    let authority = thegn_svc::provider::authority_key(&format!("{base}/v1")).unwrap();
    let account = registry::account_fingerprint("fly", &authority, credential);
    let controller = thegn_svc::vps::controller::controller_id().unwrap();
    registry::ScopedKey::new(
        "fly",
        &authority,
        &account,
        &controller,
        &thegn_svc::fly::app_name(name),
    )
    .unwrap()
}

/// A well-formed minted sandbox token (`tgi_` + 48 lowercase hex).
fn iroh_token() -> String {
    format!("tgi_{}", "ab".repeat(24))
}

#[test]
fn create_list_destroy_with_ledger() {
    let tmp = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("THEGN_DIR", tmp.path()) };
    unsafe { std::env::set_var("XDG_STATE_HOME", tmp.path().join("state")) };
    let (base, recorded) = start_mock();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Static admission is exercised through the real RemoteProvider::create
    // boundary. Every invalid field category must stop before the mock sees a
    // request and before the lifecycle ledger gets any row (checked under the
    // mutated spec's own ledger key and as a whole-ledger emptiness check).
    let over_name = "n".repeat(64);
    type Mutation = Box<dyn Fn(&mut FlySpec)>;
    let cases: Vec<(&str, Mutation)> = vec![
        (
            "unknown-size",
            Box::new(|s| s.size = "shared-cpu-3x".into()),
        ),
        ("size-case", Box::new(|s| s.size = "SHARED-CPU-2X".into())),
        (
            "snapshot-image",
            Box::new(|s| s.image = "snapshot:42".into()),
        ),
        (
            "malformed-image",
            Box::new(|s| s.image = "image:a//b".into()),
        ),
        ("image-query", Box::new(|s| s.image = "reg.io/a?b".into())),
        (
            "endpoint-userinfo",
            Box::new(|s| s.api_base = "https://user:token@example.invalid/v1".into()),
        ),
        (
            "endpoint-query",
            Box::new(|s| s.api_base = "https://example.invalid/v1?t=1".into()),
        ),
        (
            "endpoint-ipv6",
            Box::new(|s| s.api_base = "http://[garbage]/v1".into()),
        ),
        (
            "endpoint-port",
            Box::new(|s| s.api_base = "http://[::1]80/v1".into()),
        ),
        (
            "graphql-endpoint",
            Box::new(|s| s.graphql_url = "ftp://example.invalid/graphql".into()),
        ),
        (
            "name-space",
            Box::new(|s| s.name = " tg-fly-invalid ".into()),
        ),
        ("name-slash", Box::new(|s| s.name = "tg/fly".into())),
        ("name-long", Box::new(move |s| s.name = over_name.clone())),
        ("region", Box::new(|s| s.region = "ia/d".into())),
        ("org", Box::new(|s| s.org_slug = "Acme?".into())),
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
        (
            "iroh-token",
            Box::new(|s| {
                s.iroh = Some(IrohInject {
                    home_node: "c".repeat(64),
                    sandbox_auth: "auth-token-xyz".into(),
                    sandbox_id: s.name.clone(),
                })
            }),
        ),
        (
            "iroh-mismatch",
            Box::new(|s| {
                s.iroh = Some(IrohInject {
                    home_node: "c".repeat(64),
                    sandbox_auth: iroh_token(),
                    sandbox_id: "another-sandbox".into(),
                })
            }),
        ),
    ];
    for (label, mutate) in &cases {
        let mut bad = spec(&base, tmp.path());
        bad.name = format!("tg-fly-invalid-{label}");
        mutate(&mut bad);
        let ledger_key = bad.name.clone();
        let scoped = scoped_key(&base, &ledger_key, "mock-token");
        let error = rt
            .block_on(FlyProvider::new(bad).create())
            .expect_err("invalid spec must be rejected locally");
        let rendered = format!("{error:#} {error:?}");
        assert!(!rendered.contains("token@"), "{label}: {rendered}");
        assert!(
            recorded.lock().unwrap().is_empty(),
            "invalid {label} made a request"
        );
        assert!(
            registry::read(&ledger_key).is_none()
                && registry::read_scoped_at(&registry::dir(), &scoped)
                    .unwrap()
                    .is_none()
                && registry::list().is_empty(),
            "invalid {label} wrote a ledger row"
        );
    }

    let p = FlyProvider::new(spec(&base, tmp.path()));

    // --- create: app-exists → allocate IPv4 → create machine; ledger finalized.
    let handle = rt.block_on(p.create()).expect("create");
    assert_eq!(handle.id, "tg-fly-1");
    // The exec handle points at the allocated dedicated IPv4 on port 22.
    match handle.exec {
        thegn_svc::provider::ExecKind::Ssh(t) => {
            assert_eq!(t.host, "137.0.0.99");
            assert_eq!(t.port, 22);
        }
        other => panic!("expected Ssh exec, got {other:?}"),
    }
    let reqs = recorded.lock().unwrap().clone();
    // A GraphQL allocate call was made (bearer auth), and a machine POST carrying
    // scoped metadata + the sshd wiring.
    let alloc = reqs
        .iter()
        .find(|r| r.path == "/graphql" && r.body.contains("allocateIpAddress"));
    assert!(alloc.is_some(), "allocated an IPv4");
    let create = reqs
        .iter()
        .find(|r| r.method == "POST" && r.path.ends_with("/machines"))
        .expect("machine create POST");
    assert_eq!(create.auth, "Bearer mock-token");
    let cbody: serde_json::Value = serde_json::from_str(&create.body).unwrap();
    assert_eq!(cbody["config"]["metadata"]["managed-by"], "thegn");
    assert!(
        cbody["config"]["init"]["exec"][2]
            .as_str()
            .unwrap()
            .contains("sshd")
    );
    assert!(cbody["config"]["services"][0]["ports"][0]["port"] == 22);
    // No iroh injection (spec `iroh: None`) ⇒ no `env` object: today's behavior.
    assert!(
        cbody["config"].get("env").is_none(),
        "absent iroh injection leaves config free of an env object"
    );

    // Ledger finalized (provider=fly, machine id + ip recorded).
    let scoped = scoped_key(&base, "tg-fly-1", "mock-token");
    let rec = registry::read_scoped_at(&registry::dir(), &scoped)
        .expect("scoped ledger read")
        .expect("ledger record")
        .record;
    assert_eq!(rec.state, "ready");
    assert_eq!(rec.provider, "fly");
    assert_eq!(rec.instance_id, "90810");
    assert_eq!(rec.ip, "137.0.0.99");

    // --- list: ledger-based.
    assert_eq!(rt.block_on(p.list()).expect("list"), vec!["tg-fly-1"]);

    // --- destroy: deletes the app (cascades machine + IP); ledger cleared.
    rt.block_on(p.destroy("tg-fly-1")).expect("destroy");
    let reqs = recorded.lock().unwrap().clone();
    let delete = reqs
        .iter()
        .find(|request| request.method == "DELETE" && request.path.starts_with("/v1/apps/"))
        .expect("delete app request");
    assert!(
        delete.path.starts_with("/v1/apps/"),
        "delete app: {}",
        delete.path
    );
    assert!(
        registry::read_scoped_at(&registry::dir(), &scoped)
            .unwrap()
            .is_none(),
        "ledger cleared on destroy"
    );

    // Idempotent destroy.
    rt.block_on(p.destroy("never-existed"))
        .expect("idempotent destroy");

    // --- iroh injection (present case): rebuild the provider on the SAME
    // process-wide `THEGN_DIR` (this file keeps a single #[test] because the
    // registry lives under that env var, set process-wide — a second parallel
    // #[test] would race it). The machine-create POST must now carry a
    // `config.env` with the three `THEGN_*` call-home keys. The exhaustive
    // body-builder coverage lives in `machines::tests`.
    let mut s = spec(&base, tmp.path());
    s.name = "tg-fly-iroh".into();
    let home_node = "c".repeat(64);
    s.iroh = Some(IrohInject {
        home_node: home_node.clone(),
        sandbox_auth: iroh_token(),
        sandbox_id: "tg-fly-iroh".into(),
    });
    let pi = FlyProvider::new(s);
    rt.block_on(pi.create()).expect("create with iroh");
    let create = recorded
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|r| r.method == "POST" && r.path.ends_with("/machines"))
        .cloned()
        .expect("machine create POST (iroh)");
    let ibody: serde_json::Value = serde_json::from_str(&create.body).unwrap();
    let env = &ibody["config"]["env"];
    assert_eq!(env["THEGN_HOME_NODE"], home_node.as_str());
    assert_eq!(env["THEGN_SANDBOX_AUTH"], iroh_token().as_str());
    assert_eq!(env["THEGN_SANDBOX_ID"], "tg-fly-iroh");
    // Additive: the ssh key + service wiring is still present alongside iroh.
    assert_eq!(
        ibody["config"]["files"][0]["guest_path"],
        "/root/.ssh/authorized_keys"
    );
    assert!(ibody["config"]["services"][0]["ports"][0]["port"] == 22);
}
