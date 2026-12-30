#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

struct ServerChild {
    child: Child,
    finished: bool,
}

impl ServerChild {
    #[expect(
        clippy::disallowed_methods,
        reason = "test teardown reaps the owned serve child it spawned"
    )]
    fn terminate(&mut self) -> Option<ExitStatus> {
        if self.finished {
            return None;
        }
        let pid = self.child.id();
        // SAFETY: pid is the live child owned by this guard.
        let signal_result = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        assert_eq!(signal_result, 0, "SIGTERM reaches the owned serve process");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.finished = true;
                    return Some(status);
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) | Err(_) => {
                    self.child.kill().unwrap();
                    self.child.wait().unwrap();
                    self.finished = true;
                    return None;
                }
            }
        }
    }
}

impl Drop for ServerChild {
    #[allow(
        clippy::disallowed_macros,
        reason = "best-effort test teardown reporting"
    )]
    #[expect(
        clippy::disallowed_methods,
        reason = "test teardown reaps the owned serve child it spawned"
    )]
    fn drop(&mut self) {
        if !self.finished {
            let unwinding = std::thread::panicking();
            let pid = self.child.id();
            // SAFETY: pid is the live child owned by this guard.
            if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    if unwinding {
                        eprintln!(
                            "best-effort: failed to signal owned serve child during test unwind: {error}"
                        );
                    } else {
                        eprintln!("best-effort: failed to signal owned serve child: {error}");
                    }
                }
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => {
                        self.finished = true;
                        break;
                    }
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Ok(None) | Err(_) => {
                        if let Err(error) = self.child.kill()
                            && error.kind() != std::io::ErrorKind::InvalidInput
                        {
                            if unwinding {
                                eprintln!(
                                    "best-effort: failed to kill owned serve child during test unwind: {error}"
                                );
                            } else {
                                eprintln!("best-effort: failed to kill owned serve child: {error}");
                            }
                        }
                        if let Err(error) = self.child.wait() {
                            if unwinding {
                                eprintln!(
                                    "best-effort: failed to wait for owned serve child during test unwind: {error}"
                                );
                            } else {
                                eprintln!(
                                    "best-effort: failed to wait for owned serve child: {error}"
                                );
                            }
                        }
                        self.finished = true;
                        break;
                    }
                }
            }
        }
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    runtime: tempfile::TempDir,
    path: PathBuf,
    assets: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = tempfile::tempdir_in("/tmp").unwrap();
        let path = root.path().to_path_buf();
        for name in ["cwd", "config", "state", "cache", "local"] {
            std::fs::create_dir(path.join(name)).unwrap();
        }
        let assets = path.join("browser");
        std::fs::create_dir_all(assets.join("assets/nested")).unwrap();
        std::fs::write(assets.join("index.html"), "isolated-browser-bundle").unwrap();
        std::fs::write(assets.join("assets/nested/app.js"), "nested-browser-asset").unwrap();
        Self {
            _root: root,
            runtime,
            path,
            assets,
        }
    }

    fn configure_serve(&self, body: &str) {
        let config_dir = self.path.join("config/thegn");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("config.toml"), body).unwrap();
    }

    fn configure_bundle(&self, path: &Path) {
        self.configure_serve(&format!(
            "[serve]\nbrowser_bundle_dir = {:?}\n",
            path.to_string_lossy()
        ));
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .env_clear()
            .current_dir(self.path.join("cwd"))
            .env("THEGN_DIR", self.path.join("app"))
            .env("THEGN_CHANNEL", "dev")
            .env("XDG_CONFIG_HOME", self.path.join("config"))
            .env("XDG_STATE_HOME", self.path.join("state"))
            .env("XDG_CACHE_HOME", self.path.join("cache"))
            .env("XDG_RUNTIME_DIR", self.runtime.path())
            .env("TMPDIR", &self.path)
            .env("APPDATA", self.path.join("config"))
            .env("LOCALAPPDATA", self.path.join("local"))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .arg("serve")
            .arg("--bind")
            .arg("127.0.0.1:0")
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command
    }

    fn socket_path(&self) -> PathBuf {
        fn find(dir: &Path) -> Option<PathBuf> {
            let entries = std::fs::read_dir(dir).ok()?;
            for entry in entries.flatten() {
                let path = entry.path();
                if path.file_name().is_some_and(|name| name == "daemon.sock") {
                    return Some(path);
                }
                if path.is_dir()
                    && let Some(found) = find(&path)
                {
                    return Some(found);
                }
            }
            None
        }
        find(self.runtime.path()).expect("serve creates its Unix socket under XDG_RUNTIME_DIR")
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "integration test runs and reaps the real binary"
)]
#[tokio::test(flavor = "multi_thread")]
async fn cli_serve_tcp_pairs_and_requires_a_token() {
    let fixture = Fixture::new();
    fixture.configure_bundle(&fixture.assets);
    let mut child = ServerChild {
        child: fixture.command().spawn().unwrap(),
        finished: false,
    };
    let stdout = child.child.stdout.take().expect("serve stdout is piped");
    let (line_tx, line_rx) = mpsc::channel();
    let reader = std::thread::Builder::new()
        .name("thegn-t-srvout".into())
        .spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if line_tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut listening = None;
    let mut pairing = None;
    while Instant::now() < deadline && (listening.is_none() || pairing.is_none()) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match line_rx.recv_timeout(remaining.min(Duration::from_secs(1))) {
            Ok(line) if line.contains("listening on ") => {
                let address = line
                    .split_once("listening on ")
                    .and_then(|(_, rest)| rest.split_once(" (").map(|(addr, _)| addr))
                    .expect("listening line contains a bound address");
                listening = Some(address.parse::<std::net::SocketAddr>().unwrap());
            }
            Ok(line) if line.trim_start().starts_with("thegn://pair?") => {
                pairing = thegn_core::control::PairingUrl::parse(line.trim());
            }
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let addr = listening.expect("serve announces its bound TCP address within 20s");
    let pairing = pairing.expect("serve prints its startup pairing URL within 20s");
    assert_eq!(pairing.port, addr.port());

    let http = thegn_svc::reqwest_client_builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("bounded loopback HTTP client");
    let public = http.get(format!("http://{addr}/")).send().await.unwrap();
    assert_eq!(public.status(), reqwest::StatusCode::OK);
    assert_eq!(public.text().await.unwrap(), "isolated-browser-bundle");
    let nested = http
        .get(format!("http://{addr}/assets/nested/app.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(nested.status(), reqwest::StatusCode::OK);
    assert_eq!(nested.text().await.unwrap(), "nested-browser-asset");
    let protected = http
        .get(format!("http://{addr}/v1/me"))
        .send()
        .await
        .unwrap();
    assert_eq!(protected.status(), reqwest::StatusCode::UNAUTHORIZED);

    let socket = fixture.socket_path();

    let empty = thegn_svc::control::client::ControlClient::new(
        thegn_svc::control::client::ControlAddr::Tcp {
            addr: addr.to_string(),
            token: String::new(),
        },
    );
    empty
        .health()
        .await
        .expect("health is intentionally unauthenticated");
    let unauthorized = empty
        .me()
        .await
        .expect_err("identity requires a bearer token");
    assert_eq!(
        unauthorized
            .downcast_ref::<thegn_svc::control::client::ControlRequestError>()
            .map(thegn_svc::control::client::ControlRequestError::status),
        Some(401),
        "the server refuses the missing bearer token with HTTP 401"
    );

    let pair = empty
        .pair(&pairing.code, "itest")
        .await
        .expect("redeem startup pairing");
    let token = pair
        .get("token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .expect("pairing returns a nonempty read token")
        .to_owned();
    assert_eq!(
        pair.get("approved").and_then(serde_json::Value::as_bool),
        Some(true)
    );
    assert_eq!(
        pair.get("scopes").and_then(serde_json::Value::as_str),
        Some("read")
    );
    assert!(
        empty.pair(&pairing.code, "itest-again").await.is_err(),
        "pairing code is single-use"
    );

    let reader_client = thegn_svc::control::client::ControlClient::new(
        thegn_svc::control::client::ControlAddr::Tcp {
            addr: addr.to_string(),
            token: token.clone(),
        },
    );
    reader_client
        .me()
        .await
        .expect("redeemed token can read identity");
    reader_client
        .sessions()
        .await
        .expect("redeemed token can read sessions");

    // Check the filesystem boundary on the real daemon process, not only the
    // listener helpers. A local socket is usable only from its private parent.
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let socket_metadata = std::fs::symlink_metadata(&socket).expect("control socket metadata");
    let parent_metadata = std::fs::metadata(socket.parent().expect("socket parent"))
        .expect("control socket parent metadata");
    assert_eq!(socket_metadata.uid(), unsafe { libc::geteuid() });
    assert_eq!(socket_metadata.permissions().mode() & 0o777, 0o600);
    assert_eq!(parent_metadata.uid(), unsafe { libc::geteuid() });
    assert_eq!(parent_metadata.permissions().mode() & 0o777, 0o700);

    let malformed = http
        .post(format!("http://{addr}/v1/sessions"))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body("{truncated")
        .send()
        .await
        .expect("malformed JSON response");
    assert_eq!(malformed.status(), reqwest::StatusCode::BAD_REQUEST);
    reader_client
        .me()
        .await
        .expect("valid authenticated call succeeds after malformed JSON");

    let oversized = http
        .post(format!("http://{addr}/v1/sessions"))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(vec![b' '; 3 * 1024 * 1024])
        .send()
        .await
        .expect("oversized request response");
    assert_eq!(oversized.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    reader_client
        .me()
        .await
        .expect("valid authenticated call succeeds after oversized HTTP body");

    let mut connections = Vec::new();
    for _ in 0..64 {
        let http = http.clone();
        let token = token.clone();
        connections.push(tokio::spawn(async move {
            http.get(format!("http://{addr}/v1/me"))
                .bearer_auth(token)
                .send()
                .await
        }));
    }
    for connection in connections {
        let response = connection
            .await
            .expect("connection task completes")
            .expect("connection receives response");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }
    reader_client
        .health()
        .await
        .expect("daemon remains responsive after many connections");

    let unknown = thegn_svc::control::client::ControlClient::new(
        thegn_svc::control::client::ControlAddr::Tcp {
            addr: addr.to_string(),
            token: "tgp1_invalid".into(),
        },
    );
    let invalid = unknown
        .me()
        .await
        .expect_err("unknown bearer token is refused");
    assert_eq!(
        invalid
            .downcast_ref::<thegn_svc::control::client::ControlRequestError>()
            .map(thegn_svc::control::client::ControlRequestError::status),
        Some(401),
        "garbage bearer token receives HTTP 401"
    );
    reader_client
        .me()
        .await
        .expect("valid authenticated call succeeds after an invalid token");

    let status = child
        .terminate()
        .expect("normal SIGTERM exit within five seconds");
    assert!(status.success(), "serve exits cleanly on SIGTERM: {status}");
    reader.join().unwrap();
    assert!(
        !socket.exists(),
        "serve removes its Unix socket on shutdown"
    );
}

#[allow(
    clippy::disallowed_methods,
    reason = "integration test runs and reaps the real binary"
)]
#[tokio::test(flavor = "multi_thread")]
async fn cli_serve_health_listener_serves_only_health_and_ready() {
    let fixture = Fixture::new();
    fixture.configure_serve("[serve]\nhealth_bind = \"127.0.0.1:0\"\n");
    let mut child = ServerChild {
        child: fixture.command().spawn().unwrap(),
        finished: false,
    };
    let stdout = child.child.stdout.take().expect("serve stdout is piped");
    let (line_tx, line_rx) = mpsc::channel();
    let reader = std::thread::Builder::new()
        .name("thegn-t-healthout".into())
        .spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if line_tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut health = None;
    while Instant::now() < deadline && health.is_none() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match line_rx.recv_timeout(remaining.min(Duration::from_secs(1))) {
            Ok(line) if line.contains("health probe listening on ") => {
                let address = line
                    .split_once("health probe listening on ")
                    .and_then(|(_, rest)| rest.split_once(" (").map(|(addr, _)| addr))
                    .expect("health line contains a bound address");
                health = Some(address.parse::<std::net::SocketAddr>().unwrap());
            }
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let health = health.expect("serve announces its health listener within 20s");

    let http = thegn_svc::reqwest_client_builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("bounded loopback HTTP client");
    let health_response = http
        .get(format!("http://{health}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health_response.status(), reqwest::StatusCode::OK);
    let health_json: serde_json::Value = health_response.json().await.unwrap();
    assert_eq!(health_json["ok"].as_bool(), Some(true));

    // The health listener is up before the control listeners, so `/ready` may
    // answer 503 until startup finishes.
    let deadline = Instant::now() + Duration::from_secs(20);
    let ready_response = loop {
        let response = http
            .get(format!("http://{health}/ready"))
            .send()
            .await
            .unwrap();
        if response.status() == reqwest::StatusCode::OK || Instant::now() >= deadline {
            break response;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(ready_response.status(), reqwest::StatusCode::OK);
    let ready_json: serde_json::Value = ready_response.json().await.unwrap();
    assert_eq!(ready_json["ok"].as_bool(), Some(true));
    assert_eq!(ready_json["checks"]["db"]["ready"].as_bool(), Some(true));
    assert_eq!(
        ready_json["checks"]["daemon"]["ready"].as_bool(),
        Some(true)
    );
    assert_eq!(ready_json["checks"]["relay"]["ready"].as_bool(), Some(true));

    for path in [
        "/",
        "/pair",
        "/v1/pair",
        "/v1/me",
        "/v1/pairings",
        "/v1/sessions",
        "/daemon/scope",
        "/healthz",
    ] {
        let response = http
            .get(format!("http://{health}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND, "{path}");
    }
    let pair = http
        .post(format!("http://{health}/v1/pair"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(pair.status(), reqwest::StatusCode::NOT_FOUND);

    let status = child
        .terminate()
        .expect("normal SIGTERM exit within five seconds");
    assert!(status.success(), "serve exits cleanly on SIGTERM: {status}");
    reader.join().unwrap();
}

#[allow(
    clippy::disallowed_methods,
    reason = "integration test runs the real binary and waits for its owned child"
)]
#[test]
fn cli_serve_refuses_an_invalid_configured_browser_bundle_before_listening() {
    let fixture = Fixture::new();
    let missing = fixture.path.join("missing-browser-bundle");
    let regular_file = fixture.path.join("browser-bundle-file");
    std::fs::write(&regular_file, "not a directory").unwrap();
    for (path, diagnostic) in [
        (
            &missing,
            concat!(
                "serve.browser_bundle_dir cannot be opened; check the configured ",
                "browser bundle directory"
            ),
        ),
        (
            &regular_file,
            concat!(
                "serve.browser_bundle_dir must name an existing directory; check the ",
                "configured browser bundle directory"
            ),
        ),
    ] {
        fixture.configure_bundle(path);
        let mut child = ServerChild {
            child: fixture
                .command()
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
            finished: false,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.child.try_wait().unwrap() {
                child.finished = true;
                break status;
            }
            assert!(Instant::now() < deadline, "invalid config exits promptly");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(!status.success());
        let mut stderr_pipe = child.child.stderr.take().unwrap();
        let mut stderr = String::new();
        std::io::Read::read_to_string(&mut stderr_pipe, &mut stderr).unwrap();
        assert!(stderr.contains(diagnostic), "startup diagnostic: {stderr}");
        assert!(
            !stderr.contains(&path.to_string_lossy().to_string()),
            "startup diagnostic omits the configured path: {stderr}"
        );
        let mut stdout_pipe = child.child.stdout.take().unwrap();
        let mut stdout = String::new();
        std::io::Read::read_to_string(&mut stdout_pipe, &mut stdout).unwrap();
        assert!(
            !stdout.contains("listening on "),
            "startup aborted: {stdout}"
        );
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "integration test runs the real binary and reaps its owned child"
)]
#[test]
fn cli_serve_mirrors_warnings_to_non_tty_stderr() {
    const WARNING: &str = "legacy runtime daemon endpoint is not a socket";
    let fixture = Fixture::new();
    fixture.configure_bundle(&fixture.assets);
    // Initialize the private state DB before serve starts: its startup opens the
    // DB from several places at once, and a competing opener can see the empty
    // file mid-migration and refuse, which would keep the forced WARN from firing.
    drop(
        thegn_core::db::Db::open_at(&fixture.path.join("state/thegn/thegn.db"))
            .expect("initialize the isolated state db"),
    );
    // A regular file at the legacy runtime endpoint makes every daemon start
    // log one deterministic WARN, after logging is installed.
    let legacy_dir = fixture.runtime.path().join("thegn");
    std::fs::create_dir(&legacy_dir).unwrap();
    std::fs::set_permissions(
        &legacy_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    std::fs::write(legacy_dir.join("daemon.sock"), "not a socket").unwrap();

    // `THEGN_LOG` stays unset: the default configuration must be enough.
    let mut child = ServerChild {
        child: fixture.command().stderr(Stdio::piped()).spawn().unwrap(),
        finished: false,
    };
    let stdout = child.child.stdout.take().expect("serve stdout is piped");
    let mut stderr = child.child.stderr.take().expect("serve stderr is piped");
    let stderr_reader = std::thread::Builder::new()
        .name("thegn-t-warnerr".into())
        .spawn(move || {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut stderr, &mut text).unwrap();
            text
        })
        .unwrap();
    let (listening_tx, listening_rx) = mpsc::channel();
    let stdout_reader = std::thread::Builder::new()
        .name("thegn-t-warnout".into())
        .spawn(move || {
            let mut text = String::new();
            for line in BufReader::new(stdout).lines() {
                let line = line.unwrap();
                if line.contains("listening on ") {
                    listening_tx
                        .send(())
                        .expect("the test holds the receiver until this thread joins");
                }
                text.push_str(&line);
                text.push('\n');
            }
            text
        })
        .unwrap();

    let listening = listening_rx.recv_timeout(Duration::from_secs(20));
    child.terminate();
    let stderr = stderr_reader.join().unwrap();
    let stdout = stdout_reader.join().unwrap();
    assert!(
        listening.is_ok(),
        "serve announces its listener within 20s: stdout={stdout} stderr={stderr}"
    );
    let warning = stderr
        .lines()
        .find(|line| line.contains(WARNING))
        .unwrap_or_else(|| panic!("startup warning reaches stderr: {stderr}"));
    assert!(warning.contains("WARN"), "{warning}");
    assert!(
        !stdout.contains(WARNING),
        "stdout stays the banner surface: {stdout}"
    );
}
