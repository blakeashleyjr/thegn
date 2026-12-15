//! Request-encoding and stream-parsing mock for the Vercel Sandbox client — a
//! tiny no-dependency HTTP server (the `sprites_mock.rs` pattern) that records
//! every request and answers from a per-test router.
//!
//! The custody property is asserted on every test: the sentinel API token
//! appears only as `Authorization: Bearer <token>`, never in a request path,
//! query or body, and never in any error rendering.
//!
//! Touches no registry, HOME or XDG state (pure HTTP), so no `IsolatedState`.
//!

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use thegn_core::vercel::api::Scope;
use thegn_svc::vercel::VercelToken;
use thegn_svc::vercel::client::VercelClient;

pub(crate) const TOKEN: &str = "vcp_SENTINEL_token_9f8e7d6c";
pub(crate) const TEAM: &str = "team_sentinel1";
pub(crate) const PROJECT: &str = "prj_sentinel1";

#[derive(Clone, Debug)]
pub(crate) struct Recorded {
    pub(crate) method: String,
    /// Request target including the query string.
    pub(crate) target: String,
    pub(crate) headers: HashMap<String, String>,
    pub(crate) body: Vec<u8>,
}

impl Recorded {
    pub(crate) fn path(&self) -> &str {
        self.target
            .split_once('?')
            .map_or(self.target.as_str(), |(p, _)| p)
    }

    pub(crate) fn query(&self) -> HashMap<String, String> {
        self.target
            .split_once('?')
            .map(|(_, q)| {
                url::form_urlencoded::parse(q.as_bytes())
                    .into_owned()
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", String::as_str)
    }

    pub(crate) fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).expect("request body is JSON")
    }
}

pub(crate) fn assert_authorization(actual: &str, expected: &str) {
    assert!(
        actual == expected,
        "Vercel request custody: authorization header matches configured bearer token"
    );
}

pub(crate) fn assert_error_excludes_token(shown: &str, token: &str) {
    assert!(
        !shown.contains(token),
        "Vercel error custody: rendered error excludes the token"
    );
}

/// One canned answer.
pub(crate) struct Reply {
    pub(crate) status: &'static str,
    pub(crate) headers: Vec<(&'static str, String)>,
    pub(crate) body: Vec<u8>,
    /// Omit `Content-Length` (close-delimited body).
    pub(crate) no_length: bool,
    /// Keep the connection open this long after writing (a live follow).
    pub(crate) hold: Duration,
}

impl Reply {
    pub(crate) fn new(status: &'static str, ctype: &str, body: impl Into<Vec<u8>>) -> Self {
        Reply {
            status,
            headers: vec![("Content-Type", ctype.to_string())],
            body: body.into(),
            no_length: false,
            hold: Duration::ZERO,
        }
    }

    pub(crate) fn json(status: &'static str, v: serde_json::Value) -> Self {
        Reply::new(status, "application/json", v.to_string())
    }

    pub(crate) fn ndjson(lines: &[serde_json::Value]) -> Self {
        let mut body = String::new();
        for line in lines {
            body.push_str(&line.to_string());
            body.push('\n');
        }
        Reply::new("200 OK", "application/x-ndjson", body)
    }
}

type Router = Arc<dyn Fn(&Recorded) -> Reply + Send + Sync>;

pub(crate) struct Mock {
    pub(crate) base: String,
    recorded: Arc<Mutex<Vec<Recorded>>>,
}

impl Mock {
    pub(crate) fn start(router: impl Fn(&Recorded) -> Reply + Send + Sync + 'static) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec = recorded.clone();
        let router: Router = Arc::new(router);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let rec = rec.clone();
                let router = router.clone();
                thread::spawn(move || handle(stream, &rec, &router));
            }
        });
        Mock {
            base: format!("http://127.0.0.1:{port}"),
            recorded,
        }
    }

    pub(crate) fn client(&self) -> VercelClient {
        self.client_with_token(TOKEN)
    }

    pub(crate) fn client_with_token(&self, token: &str) -> VercelClient {
        // Same redirect policy as the production provider client; only ambient
        // proxies are dropped so loopback requests reach the mock.
        let http = thegn_svc::reqwest_client_builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("proxy-free test HTTP client builds");
        VercelClient::new_with_http_client(
            &self.base,
            VercelToken::new(token.into()),
            Scope {
                team_id: TEAM.into(),
                project_id: PROJECT.into(),
            },
            http,
        )
        .expect("loopback http base is admitted")
    }

    pub(crate) fn requests(&self) -> Vec<Recorded> {
        self.recorded.lock().unwrap().clone()
    }

    /// The custody property, for every recorded request and every error.
    pub(crate) fn assert_custody(&self, errors: &[&anyhow::Error]) {
        self.assert_custody_of(TOKEN, errors);
    }

    /// The custody assertion for a client built with `token`.
    pub(crate) fn assert_custody_of(&self, token: &str, errors: &[&anyhow::Error]) {
        for r in self.requests() {
            assert!(
                !r.target.contains(token),
                "Vercel request custody: target excludes the token"
            );
            assert!(
                !String::from_utf8_lossy(&r.body).contains(token),
                "Vercel request custody: body excludes the token"
            );
            for (name, value) in &r.headers {
                if name != "authorization" {
                    assert!(
                        !value.contains(token),
                        "Vercel request custody: non-authorization header excludes the token"
                    );
                }
            }
            assert_authorization(r.header("authorization"), &format!("Bearer {token}"));
            assert!(
                r.header("user-agent").starts_with("thegn/"),
                "Vercel request custody: user-agent identifies thegn"
            );
            assert_eq!(
                r.query().get("teamId").map(String::as_str),
                Some(TEAM),
                "Vercel request custody: query contains the configured team"
            );
        }
        for e in errors {
            for shown in [format!("{e}"), format!("{e:#}"), format!("{e:?}")] {
                assert_error_excludes_token(&shown, token);
                assert!(
                    !shown.contains(&self.base),
                    "Vercel error custody: rendered error excludes the request URL"
                );
                assert!(
                    !shown.contains("teamId="),
                    "Vercel error custody: rendered error excludes scoped query parameters"
                );
            }
        }
    }
}

fn handle(mut stream: TcpStream, rec: &Mutex<Vec<Recorded>>, router: &Router) {
    let mut line = String::new();
    if read_line(&mut stream, &mut line).is_none() {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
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
        if let Some((name, value)) = t.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0usize);
    let mut body = vec![0u8; content_length];
    if content_length > 0 && stream.read_exact(&mut body).is_err() {
        return;
    }
    let req = Recorded {
        method,
        target,
        headers,
        body,
    };
    rec.lock().unwrap().push(req.clone());
    let reply = if req.method == "PATCH"
        && req.path().starts_with("/v2/sandboxes/")
        && req
            .json()
            .get("networkPolicy")
            .and_then(|p| p.get("type"))
            .is_some()
    {
        Reply::json(
            "400 Bad Request",
            serde_json::json!({"error": "legacy network policy"}),
        )
    } else if req.path().ends_with("/stdin") {
        let has_attached_command = rec.lock().unwrap().iter().any(|prior| {
            prior.method == "POST"
                && prior.path().ends_with("/cmd")
                && prior
                    .json()
                    .get("attachStdin")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
        });
        if has_attached_command {
            (**router)(&req)
        } else {
            Reply::json(
                "400 Bad Request",
                serde_json::json!({"error": "stdin not attached"}),
            )
        }
    } else if req.path().ends_with("/cmd")
        && req.json().get("wait") == Some(&serde_json::Value::Bool(true))
        && req.json().get("logs") != Some(&serde_json::Value::Bool(true))
    {
        Reply::new("200 OK", "application/x-ndjson", Vec::new())
    } else {
        (**router)(&req)
    };
    let mut head = format!("HTTP/1.1 {}\r\n", reply.status);
    for (name, value) in &reply.headers {
        writeln!(head, "{name}: {value}\r").expect("writing to String cannot fail");
    }
    if !reply.no_length {
        writeln!(head, "Content-Length: {}\r", reply.body.len())
            .expect("writing to String cannot fail");
    }
    head.push_str("Connection: close\r\n\r\n");
    if stream.write_all(head.as_bytes()).is_err()
        || stream.write_all(&reply.body).is_err()
        || stream.flush().is_err()
    {
        return;
    }
    if !reply.hold.is_zero() {
        thread::sleep(reply.hold);
    }
}

fn read_line(reader: &mut TcpStream, out: &mut String) -> Option<()> {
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

pub(crate) fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Runtime::new().unwrap()
}

pub(crate) fn sandbox_json(name: &str) -> serde_json::Value {
    serde_json::json!({
        "sandbox": {
            "name": name,
            "status": "running",
            "currentSessionId": "sess_1",
            "vcpus": 2,
            "memory": 4096,
            "createdAt": 1_700_000_000_000_i64
        },
        "session": {
            "id": "sess_1",
            "status": "running"
        },
        "routes": [],
        "resumed": false
    })
}

pub(crate) fn not_found() -> Reply {
    Reply::json(
        "404 Not Found",
        serde_json::json!({"error": {"code": "not_found"}}),
    )
}
