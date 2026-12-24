use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use super::*;

const SECRET_KEY: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";

#[derive(Clone, Debug)]
struct Captured {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

type Route = Box<dyn Fn(&Captured) -> (u16, String) + Send>;

/// A loopback HTTP/1.1 server that answers one request per connection.
struct MockServer {
    base: String,
    requests: Arc<Mutex<Vec<Captured>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start(route: Route) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("thegn-awsmock".to_owned())
            .spawn(move || {
                while !stopping.load(Ordering::Acquire) {
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                            continue;
                        }
                        Err(_) => break,
                    };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    let mut parts = line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_owned();
                    let path = parts.next().unwrap_or_default().to_owned();
                    let mut headers = HashMap::new();
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        let header = header.trim_end();
                        if header.is_empty() {
                            break;
                        }
                        let (name, value) = header.split_once(':').unwrap();
                        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
                    }
                    let length: usize = headers
                        .get("content-length")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let captured = Captured {
                        method,
                        path,
                        headers,
                        body: String::from_utf8(body).unwrap(),
                    };
                    let (status, reply) = route(&captured);
                    seen.lock().unwrap().push(captured);
                    write!(
                        stream,
                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    )
                    .unwrap();
                }
            })
            .unwrap();
        Self {
            base,
            requests,
            stop,
            thread: Some(thread),
        }
    }

    fn requests(&self) -> Vec<Captured> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            assert!(thread.join().is_ok(), "AWS mock server thread panicked");
        }
    }
}

fn env_from(pairs: Vec<(&'static str, String)>) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<&'static str, String> = pairs.into_iter().collect();
    move |name: &str| map.get(name).cloned()
}

fn unreachable_metadata() -> MetadataEndpoints {
    // Port 9 on loopback refuses quickly; any fallthrough to metadata fails.
    MetadataEndpoints {
        imds: "http://127.0.0.1:9".to_owned(),
        ecs: "http://127.0.0.1:9".to_owned(),
    }
}

fn now() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-12-23T10:20:30Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
}

/// Recompute the SigV4 signature from what the server actually received.
fn expected_authorization(request: &Captured, credentials: &Credentials, service: &str) -> String {
    let mut headers: Vec<(String, String)> = [
        "content-type",
        "host",
        "x-amz-date",
        "x-amz-security-token",
        "x-amz-target",
    ]
    .iter()
    .filter_map(|name| {
        request
            .headers
            .get(*name)
            .map(|v| ((*name).to_owned(), v.clone()))
    })
    .collect();
    headers.sort();
    authorization(
        credentials,
        "us-east-1",
        service,
        &request.headers["x-amz-date"],
        &request.method,
        &request.path,
        "",
        &headers,
        request.body.as_bytes(),
    )
}

#[test]
fn hmac_sha256_matches_rfc_4231_case_2() {
    assert_eq!(
        hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    // Keys longer than the block are hashed first (RFC 4231 case 6).
    assert_eq!(
        hex(&hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
}

#[test]
fn sigv4_matches_the_aws_documentation_example() {
    let credentials = Credentials {
        access_key_id: "AKIDEXAMPLE".to_owned(),
        secret_access_key: SECRET_KEY.to_owned(),
        session_token: None,
    };
    assert_eq!(
        hex(&signing_key(SECRET_KEY, "20150830", "us-east-1", "iam")),
        "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
    );
    let headers = vec![
        (
            "content-type".to_owned(),
            "application/x-www-form-urlencoded; charset=utf-8".to_owned(),
        ),
        ("host".to_owned(), "iam.amazonaws.com".to_owned()),
        ("x-amz-date".to_owned(), "20150830T123600Z".to_owned()),
    ];
    assert_eq!(
        authorization(
            &credentials,
            "us-east-1",
            "iam",
            "20150830T123600Z",
            "GET",
            "/",
            "Action=ListUsers&Version=2010-05-08",
            &headers,
            b"",
        ),
        "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/iam/aws4_request, \
         SignedHeaders=content-type;host;x-amz-date, \
         Signature=5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
    );
}

#[test]
fn secrets_manager_read_is_signed_with_environment_credentials() {
    let server = MockServer::start(Box::new(|_| {
        (
            200,
            r#"{"Name":"seal","SecretString":"fixture-seal-key"}"#.to_owned(),
        )
    }));
    let env = env_from(vec![
        ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE".to_owned()),
        ("AWS_SECRET_ACCESS_KEY", SECRET_KEY.to_owned()),
        ("AWS_SESSION_TOKEN", "fixture-session".to_owned()),
        ("AWS_REGION", "us-east-1".to_owned()),
        ("AWS_ENDPOINT_URL_SECRETS_MANAGER", server.base.clone()),
    ]);
    let key = fetch_key_with(
        &env,
        &unreachable_metadata(),
        &AwsKeyRequest::SecretsManager("thegn/seal".to_owned()),
        now(),
    )
    .unwrap();
    assert_eq!(key, b"fixture-seal-key");

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.headers["x-amz-target"],
        "secretsmanager.GetSecretValue"
    );
    assert_eq!(request.headers["x-amz-date"], "20261223T102030Z");
    assert_eq!(request.headers["x-amz-security-token"], "fixture-session");
    assert_eq!(request.body, r#"{"SecretId":"thegn/seal"}"#);
    let credentials = Credentials {
        access_key_id: "AKIDEXAMPLE".to_owned(),
        secret_access_key: SECRET_KEY.to_owned(),
        session_token: Some("fixture-session".to_owned()),
    };
    assert_eq!(
        request.headers["authorization"],
        expected_authorization(request, &credentials, "secretsmanager")
    );
    assert!(request.headers["authorization"].contains(
        "Credential=AKIDEXAMPLE/20261223/us-east-1/secretsmanager/aws4_request, \
         SignedHeaders=content-type;host;x-amz-date;x-amz-security-token;x-amz-target,"
    ));
}

#[test]
fn kms_decrypt_uses_imdsv2_role_credentials_and_region() {
    let server = MockServer::start(Box::new(|request| {
        let token_ok = request
            .headers
            .get("x-aws-ec2-metadata-token")
            .is_some_and(|t| t == "imds-session");
        match (request.method.as_str(), request.path.as_str()) {
            ("PUT", "/latest/api/token") => (200, "imds-session".to_owned()),
            (_, _) if request.path.starts_with("/latest/") && !token_ok => (401, String::new()),
            ("GET", "/latest/meta-data/iam/security-credentials/") => {
                (200, "thegn-server-role\n".to_owned())
            }
            ("GET", "/latest/meta-data/iam/security-credentials/thegn-server-role") => (
                200,
                format!(
                    r#"{{"Code":"Success","AccessKeyId":"ASIAEXAMPLE","SecretAccessKey":"{SECRET_KEY}","Token":"role-session"}}"#
                ),
            ),
            ("GET", "/latest/meta-data/placement/region") => (200, "us-east-1".to_owned()),
            ("POST", "/") => (
                200,
                format!(r#"{{"Plaintext":"{}"}}"#, B64.encode(b"kms-fixture-key")),
            ),
            _ => (404, String::new()),
        }
    }));
    let env = env_from(vec![("AWS_ENDPOINT_URL_KMS", server.base.clone())]);
    let endpoints = MetadataEndpoints {
        imds: server.base.clone(),
        ecs: "http://127.0.0.1:9".to_owned(),
    };
    let key = fetch_key_with(
        &env,
        &endpoints,
        &AwsKeyRequest::KmsDecrypt(b"\x01\x02ciphertext".to_vec()),
        now(),
    )
    .unwrap();
    assert_eq!(key, b"kms-fixture-key");

    let requests = server.requests();
    let token_puts = requests.iter().filter(|r| r.method == "PUT").count();
    assert_eq!(token_puts, 1, "one IMDSv2 session serves every lookup");
    assert_eq!(
        requests[0].headers["x-aws-ec2-metadata-token-ttl-seconds"],
        "300"
    );
    let decrypt = requests.iter().find(|r| r.method == "POST").unwrap();
    assert_eq!(decrypt.headers["x-amz-target"], "TrentService.Decrypt");
    assert_eq!(decrypt.headers["x-amz-security-token"], "role-session");
    assert_eq!(
        decrypt.body,
        format!(
            r#"{{"CiphertextBlob":"{}"}}"#,
            B64.encode(b"\x01\x02ciphertext")
        )
    );
    let credentials = Credentials {
        access_key_id: "ASIAEXAMPLE".to_owned(),
        secret_access_key: SECRET_KEY.to_owned(),
        session_token: Some("role-session".to_owned()),
    };
    assert_eq!(
        decrypt.headers["authorization"],
        expected_authorization(decrypt, &credentials, "kms")
    );
}

#[test]
fn ecs_task_role_credentials_come_from_the_relative_uri() {
    let server = MockServer::start(Box::new(|request| match request.path.as_str() {
        "/v2/credentials/task-fixture" => (
            200,
            format!(
                r#"{{"AccessKeyId":"ASIATASK","SecretAccessKey":"{SECRET_KEY}","Token":"task-session"}}"#
            ),
        ),
        "/" => (
            200,
            format!(r#"{{"SecretBinary":"{}"}}"#, B64.encode(b"binary-key")),
        ),
        _ => (404, String::new()),
    }));
    let env = env_from(vec![
        (
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "/v2/credentials/task-fixture".to_owned(),
        ),
        ("AWS_REGION", "us-east-1".to_owned()),
        ("AWS_ENDPOINT_URL", server.base.clone()),
    ]);
    let endpoints = MetadataEndpoints {
        imds: "http://127.0.0.1:9".to_owned(),
        ecs: server.base.clone(),
    };
    let key = fetch_key_with(
        &env,
        &endpoints,
        &AwsKeyRequest::SecretsManager(
            "arn:aws:secretsmanager:us-east-1:000000000000:secret:seal".to_owned(),
        ),
        now(),
    )
    .unwrap();
    assert_eq!(key, b"binary-key");
    let api = server
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap();
    assert_eq!(api.headers["x-amz-security-token"], "task-session");
    assert!(api.headers["authorization"].contains("Credential=ASIATASK/"));
}

#[test]
fn refusal_redacts_remote_error_types_and_credentials() {
    let sentinel = "credential-sentinel-should-not-escape";
    let server = MockServer::start(Box::new(move |_| {
        (
            400,
            format!(r#"{{"__type":"{sentinel}","message":"denied"}}"#),
        )
    }));
    let env = env_from(vec![
        ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE".to_owned()),
        ("AWS_SECRET_ACCESS_KEY", SECRET_KEY.to_owned()),
        ("AWS_REGION", "us-east-1".to_owned()),
        ("AWS_ENDPOINT_URL_KMS", server.base.clone()),
    ]);
    let error = fetch_key_with(
        &env,
        &unreachable_metadata(),
        &AwsKeyRequest::KmsDecrypt(b"blob".to_vec()),
        now(),
    )
    .unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("400"), "{message}");
    assert!(!message.contains(SECRET_KEY), "{message}");
    assert!(!message.contains(sentinel), "{message}");
}

#[test]
fn malformed_encoded_key_material_is_not_repeated_in_errors() {
    let sentinel = "malformed-key-sentinel";
    let server = MockServer::start(Box::new(move |_| {
        (200, format!(r#"{{"Plaintext":"{sentinel}"}}"#))
    }));
    let env = env_from(vec![
        ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE".to_owned()),
        ("AWS_SECRET_ACCESS_KEY", SECRET_KEY.to_owned()),
        ("AWS_REGION", "us-east-1".to_owned()),
        ("AWS_ENDPOINT_URL_KMS", server.base.clone()),
    ]);
    let error = fetch_key_with(
        &env,
        &unreachable_metadata(),
        &AwsKeyRequest::KmsDecrypt(b"ciphertext".to_vec()),
        now(),
    )
    .unwrap_err();
    assert!(!format!("{error:#}").contains(sentinel));
}

#[test]
fn token_file_rejects_content_over_the_advertised_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token");
    std::fs::write(&path, vec![b'x'; MAX_TOKEN_FILE_BYTES as usize + 1]).unwrap();
    let error = read_token_file(path.to_str().unwrap()).unwrap_err();
    assert!(error.to_string().contains("exceeds"), "{error}");
}

#[test]
fn api_transport_error_does_not_repeat_endpoint_query_data() {
    let sentinel = "credential-uri-sentinel";
    let env = env_from(vec![
        ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE".to_owned()),
        ("AWS_SECRET_ACCESS_KEY", SECRET_KEY.to_owned()),
        ("AWS_REGION", "us-east-1".to_owned()),
        (
            "AWS_ENDPOINT_URL_KMS",
            format!("http://127.0.0.1:9/?token={sentinel}"),
        ),
    ]);
    let error = fetch_key_with(
        &env,
        &unreachable_metadata(),
        &AwsKeyRequest::KmsDecrypt(b"ciphertext".to_vec()),
        now(),
    )
    .unwrap_err();
    assert!(!format!("{error:#}").contains(sentinel));
}

#[test]
fn empty_secret_is_refused() {
    let server = MockServer::start(Box::new(|_| (200, r#"{"SecretString":"  \n"}"#.to_owned())));
    let env = env_from(vec![
        ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE".to_owned()),
        ("AWS_SECRET_ACCESS_KEY", SECRET_KEY.to_owned()),
        ("AWS_REGION", "us-east-1".to_owned()),
        ("AWS_ENDPOINT_URL", server.base.clone()),
    ]);
    let error = fetch_key_with(
        &env,
        &unreachable_metadata(),
        &AwsKeyRequest::SecretsManager("seal".to_owned()),
        now(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("no key material"), "{error}");
}

#[test]
fn disabled_metadata_without_credentials_fails_closed() {
    let env = env_from(vec![
        ("AWS_EC2_METADATA_DISABLED", "true".to_owned()),
        ("AWS_REGION", "us-east-1".to_owned()),
    ]);
    let error = fetch_key_with(
        &env,
        &unreachable_metadata(),
        &AwsKeyRequest::SecretsManager("seal".to_owned()),
        now(),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("AWS_EC2_METADATA_DISABLED"),
        "{error}"
    );
}

#[test]
fn endpoints_refuse_plain_http_off_loopback() {
    let request = AwsKeyRequest::SecretsManager("seal".to_owned());
    let env = env_from(vec![(
        "AWS_ENDPOINT_URL_SECRETS_MANAGER",
        "http://secretsmanager.example.test".to_owned(),
    )]);
    assert!(resolve_endpoint(&env, &request, "us-east-1").is_err());

    let none = env_from(vec![]);
    assert_eq!(
        resolve_endpoint(&none, &request, "eu-west-2")
            .unwrap()
            .as_str(),
        "https://secretsmanager.eu-west-2.amazonaws.com/"
    );
    assert_eq!(
        resolve_endpoint(&none, &AwsKeyRequest::KmsDecrypt(Vec::new()), "cn-north-1")
            .unwrap()
            .as_str(),
        "https://kms.cn-north-1.amazonaws.com.cn/"
    );

    let allowed = |url: &str| container_endpoint_allowed(&reqwest::Url::parse(url).unwrap());
    assert!(allowed("http://169.254.170.23/v1/credentials"));
    assert!(allowed("http://127.0.0.1:8080/creds"));
    assert!(allowed("https://creds.example.test/"));
    assert!(!allowed("http://creds.example.test/"));
    assert!(!allowed("http://169.254.169.254/"));
}

#[test]
fn debug_output_redacts_secrets() {
    let credentials = Credentials {
        access_key_id: "AKIDEXAMPLE".to_owned(),
        secret_access_key: SECRET_KEY.to_owned(),
        session_token: Some("session-fixture".to_owned()),
    };
    let shown = format!("{credentials:?}");
    assert!(!shown.contains(SECRET_KEY) && !shown.contains("session-fixture"));
    let request = AwsKeyRequest::KmsDecrypt(b"ciphertext".to_vec());
    assert_eq!(format!("{request:?}"), "KmsDecrypt(<10 bytes>)");
}
