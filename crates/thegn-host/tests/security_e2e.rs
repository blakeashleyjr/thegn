use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use thegn_core::config::{SandboxBackend, SandboxProfile};
use thegn_core::placement::Placement;
use thegn_core::remote::GitLoc;
use thegn_core::sandbox::{self, Backend};
use thegn_core::store::WorktreeAuxStore;
use thegn_core::testenv::{IsolatedState, state_env_all};

const PROCESS_TIMEOUT: Duration = Duration::from_secs(10);
const OUTPUT_LIMIT: u64 = 64 * 1024;
const BUS_SENTINEL: &str = "unix:path=/nonexistent/tg-sec-bus-sentinel";

struct Captured {
    program: String,
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

struct RunningDaemon {
    child: Child,
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let timeout = Duration::from_secs(2);
        if let Err(error) = self.child.kill()
            && error.kind() != std::io::ErrorKind::InvalidInput
        {
            let _write_result = writeln!(
                std::io::stderr().lock(),
                "security_e2e: could not kill daemon during cleanup: {error}"
            );
            return;
        }
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                Ok(None) => {
                    let _write_result = writeln!(
                        std::io::stderr().lock(),
                        "security_e2e: daemon did not exit after kill within {timeout:?}"
                    );
                    return;
                }
                Err(error) => {
                    let _write_result = writeln!(
                        std::io::stderr().lock(),
                        "security_e2e: could not poll daemon during cleanup: {error}"
                    );
                    return;
                }
            }
        }
    }
}

fn spawn_captured(command: &mut Command, stdout: &Path, stderr: &Path) -> Child {
    let stdout_file = File::create(stdout).expect("create bounded stdout capture");
    let stderr_file = File::create(stderr).expect("create bounded stderr capture");
    command
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn bounded child process")
}

fn spawn_quiet(command: &mut Command) -> Child {
    command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn isolated daemon")
}

fn read_capped(path: &Path) -> Vec<u8> {
    let file = File::open(path).expect("open captured child output");
    let mut bytes = Vec::new();
    file.take(OUTPUT_LIMIT)
        .read_to_end(&mut bytes)
        .expect("read capped child output");
    bytes
}

fn enforce_capture_cap(path: &Path) {
    if let Ok(metadata) = fs::metadata(path)
        && metadata.len() > OUTPUT_LIMIT
    {
        let file = File::options()
            .write(true)
            .open(path)
            .expect("open child capture for truncation");
        file.set_len(OUTPUT_LIMIT)
            .expect("cap child output capture");
    }
}

fn stop_child_bounded(child: &mut Child, timeout: Duration) {
    if let Err(error) = child.kill()
        && error.kind() != std::io::ErrorKind::InvalidInput
    {
        panic!("could not kill child during bounded cleanup: {error}");
    }
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait().expect("poll child cleanup").is_some() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "child did not exit after kill within {timeout:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_bounded(
    mut child: Child,
    program: String,
    stdout: &Path,
    stderr: &Path,
    timeout: Duration,
) -> Captured {
    let deadline = Instant::now() + timeout;
    loop {
        enforce_capture_cap(stdout);
        enforce_capture_cap(stderr);
        match child.try_wait().expect("poll bounded child process") {
            Some(status) => {
                return Captured {
                    program,
                    status,
                    stdout: read_capped(stdout),
                    stderr: read_capped(stderr),
                };
            }
            None if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            None => {
                stop_child_bounded(&mut child, Duration::from_secs(2));
                panic!("child exceeded its {timeout:?} total deadline");
            }
        }
    }
}

fn run_bounded(
    command: &mut Command,
    capture_dir: &Path,
    label: &str,
    timeout: Duration,
) -> Captured {
    let stdout = capture_dir.join(format!("{label}.stdout"));
    let stderr = capture_dir.join(format!("{label}.stderr"));
    let program = command.get_program().to_string_lossy().into_owned();
    let child = spawn_captured(command, &stdout, &stderr);
    wait_bounded(child, program, &stdout, &stderr, timeout)
}

fn required_prerequisites() -> bool {
    if !thegn_core::testenv::require_or_skip(
        "THEGN_REQUIRE_SECURITY_TESTS=1",
        std::env::var("THEGN_REQUIRE_SECURITY_TESTS").as_deref() == Ok("1"),
    ) {
        return false;
    }
    if !cfg!(target_os = "linux") {
        panic!("security-e2e requires Linux");
    }
    let Some(path) = std::env::var_os("PATH") else {
        panic!("security-e2e requires PATH to locate bwrap");
    };
    let Some(bwrap) = std::env::split_paths(&path)
        .map(|dir| dir.join("bwrap"))
        .find(|candidate| candidate.is_file())
    else {
        if !thegn_core::testenv::require_or_skip("bwrap on PATH", false) {
            return false;
        }
        unreachable!("required_or_skip must reject unavailable bwrap");
    };
    let probe_dir = tempfile::tempdir().expect("private bwrap probe directory");
    let probe = run_bounded(
        Command::new(bwrap).args(["--unshare-user", "--ro-bind", "/", "/", "true"]),
        probe_dir.path(),
        "userns-probe",
        PROCESS_TIMEOUT,
    );
    if !probe.status.success()
        && !thegn_core::testenv::require_or_skip("working bwrap user namespaces", false)
    {
        return false;
    }
    let config = thegn_core::config::SandboxConfig {
        enabled: true,
        backend: SandboxBackend::Bwrap,
        backend_chain: vec!["bwrap".into()],
        profile: SandboxProfile::Hardened,
        ..Default::default()
    };
    let location = GitLoc::from_db(
        probe_dir
            .path()
            .to_str()
            .expect("bwrap probe path is UTF-8"),
        None,
    );
    let resolves_bwrap = sandbox::resolve_placed_exact(
        &config,
        &location,
        "security-e2e-prerequisite",
        SandboxProfile::Hardened,
        Placement::Local,
    )
    .is_some_and(|spec| spec.backend == Backend::Bwrap);
    resolves_bwrap
        || thegn_core::testenv::require_or_skip("bwrap hardened pane backend resolution", false)
}

struct Fixture {
    state: IsolatedState,
    /// Keep the daemon runtime outside isolated HOME: hardened panes bind HOME
    /// read-only, and Unix socket connects still work through that bind. In
    /// production the runtime is under `/run/user/<uid>`, which bwrap does not mount.
    runtime: Option<tempfile::TempDir>,
    worktree: tempfile::TempDir,
    captures: tempfile::TempDir,
    _marker_dir: tempfile::TempDir,
    marker: PathBuf,
    socket: PathBuf,
    daemon: RunningDaemon,
    _endpoint_cleanup: Option<EndpointCleanup>,
    endpoint_layout: &'static str,
}

struct EndpointCleanup(PathBuf);

impl Drop for EndpointCleanup {
    fn drop(&mut self) {
        let lock = self.0.with_extension("sock.lock");
        for path in [self.0.as_path(), lock.as_path()] {
            if let Err(error) = fs::remove_file(path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                let _write_result = writeln!(
                    std::io::stderr().lock(),
                    "security_e2e: could not remove fallback endpoint {}: {error}",
                    path.display()
                );
            }
        }
        let Some(euid) = thegn_svc::ipc::effective_uid() else {
            return;
        };
        let Some(parent) = self.0.parent() else {
            return;
        };
        let expected_prefix = format!("thegn-{euid}-");
        if parent.parent() == Some(Path::new("/tmp"))
            && parent
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(&expected_prefix))
            && let Err(error) = fs::remove_dir(parent)
        {
            let _write_result = writeln!(
                std::io::stderr().lock(),
                "security_e2e: could not remove fallback endpoint directory {}: {error}",
                parent.display()
            );
        }
    }
}

/// The test launches panes with a private XDG_RUNTIME_DIR that has no user
/// bus, so the host CPU-cap scope wrapper cannot run there. That cap is a
/// resource ceiling, not containment; bwrap remains the boundary under test.
/// A nice/ionice soft-cap prefix needs no bus and is left intact.
fn pane_argv_for_isolated_runtime(argv: Vec<String>) -> Vec<String> {
    thegn_core::sandbox_cpucap::strip_pane_cap(&argv).to_vec()
}

#[test]
fn security_e2e_pane_argv_strips_only_the_cpu_cap() {
    let capped = [
        "systemd-run",
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        "--slice=thegn.slice",
        "-p",
        "CPUQuota=800%",
        "--",
        "bwrap",
        "--unshare-user",
        "--",
        "sh",
        "-lc",
        "true",
    ]
    .map(str::to_owned)
    .to_vec();
    let peeled = pane_argv_for_isolated_runtime(capped);
    assert_eq!(
        peeled,
        ["bwrap", "--unshare-user", "--", "sh", "-lc", "true"]
            .map(str::to_owned)
            .to_vec()
    );
    assert_eq!(thegn_core::sandbox_truth::observed(&peeled), Backend::Bwrap);

    let soft_capped = ["nice", "-n", "10", "bwrap", "--", "sh"]
        .map(str::to_owned)
        .to_vec();
    assert_eq!(
        pane_argv_for_isolated_runtime(soft_capped.clone()),
        soft_capped
    );

    let bare = ["bwrap", "--", "sh"].map(str::to_owned).to_vec();
    assert_eq!(pane_argv_for_isolated_runtime(bare.clone()), bare);
    // Soft-cap observation is pinned in thegn-core `sandbox_truth_tests`.
}

#[test]
fn security_e2e_secret_sentinel_catalogue_is_absent_from_diagnostic_artifacts() {
    let state = tempfile::tempdir().expect("isolated diagnostic state");
    let state_root = state.path();
    let diagnostics_dir = state_root.join("state/thegn");
    let crash_dir = diagnostics_dir.join("crash");
    fs::create_dir_all(&crash_dir).expect("create isolated crash directory");

    let sentinels = [
        "env-secret-sentinel-7a1",
        "file-secret-sentinel-8b2",
        "bearer-secret-sentinel-9c3",
        "url-secret-sentinel-1d4",
        "ssh-key-secret-sentinel-2e5",
    ];
    let event = format!(
        "API_KEY={} secret=file:{} Authorization: Bearer {} GET https://user:{}@build-host-1.example/path\n-----BEGIN OPENSSH PRIVATE KEY-----\n{}\n-----END OPENSSH PRIVATE KEY-----\n",
        sentinels[0], sentinels[1], sentinels[2], sentinels[3], sentinels[4]
    );
    let log_dir = diagnostics_dir.join("logs");
    fs::create_dir_all(&log_dir).expect("create isolated log directory");
    let log_path = log_dir.join("thegn.log");
    let config_dir = state_root.join(".config/thegn");
    fs::create_dir_all(&config_dir).expect("create isolated config directory");
    fs::write(
        config_dir.join("config.toml"),
        format!("[log]\ndir = {:?}\n", log_dir),
    )
    .expect("configure isolated log sink");
    let log_config = thegn_core::config::LogConfig {
        dir: log_dir.to_string_lossy().into_owned(),
        file: true,
        ..Default::default()
    };
    thegn_core::log_trace::install(thegn_core::log_trace::Role::Host, &log_config);
    tracing::warn!(raw_event = %event, "security e2e diagnostic event");
    let historical_log = log_dir.join("thegn-daemon.log");
    fs::write(&historical_log, format!("historical-marker-3f6\n{event}"))
        .expect("seed raw historical log");

    let report = thegn_core::diagnostics::CrashReport {
        identity: thegn_core::diagnostics::Identity::default(),
        run_id: "security-e2e".into(),
        proc_kind: thegn_core::diagnostics::ProcKind::Cli,
        thread: "security-e2e".into(),
        panic_line: event.clone(),
        backtrace: "synthetic test backtrace".into(),
        ring_tail: Vec::new(),
        contained: false,
    };
    let crash_path = crash_dir.join("security-e2e.txt");
    fs::write(&crash_path, report.render()).expect("write redacted crash report");
    fs::write(crash_dir.join("old.txt"), &event).expect("write raw old crash text");

    let database_path = diagnostics_dir.join("thegn.db");
    let database = thegn_core::db::Db::open_at(&database_path).expect("create isolated state DB");
    database
        .enqueue_merge("/private/security-e2e", "security-e2e", "main")
        .expect("seed diagnostic DB row");
    database
        .update_merge_status(
            "/private/security-e2e",
            "gate_error",
            None,
            None,
            Some(&event),
        )
        .expect("persist gate error diagnostic");
    drop(database);

    let archive_path = state_root.join("support.tar.gz");
    let captures = tempfile::tempdir_in(state_root).expect("isolated command captures");
    let mut bundle = Command::new(env!("CARGO_BIN_EXE_thegn"));
    bundle
        .args(["doctor", "bundle", "--out"])
        .arg(&archive_path)
        .envs(state_env_all(state_root))
        .env("API_KEY", sentinels[0])
        .env("THEGN_LOG", "debug");
    let captured = run_bounded(
        &mut bundle,
        captures.path(),
        "secret-bundle",
        PROCESS_TIMEOUT,
    );
    assert!(
        captured.status.success(),
        "support bundle failed: {}",
        String::from_utf8_lossy(&captured.stderr)
    );
    for stream_name in ["stdout", "stderr"] {
        let stream = if stream_name == "stdout" {
            &captured.stdout
        } else {
            &captured.stderr
        };
        let stream = String::from_utf8_lossy(stream);
        for sentinel in sentinels {
            assert!(
                !stream.contains(sentinel),
                "bundle CLI {stream_name} contains {sentinel}: {stream}"
            );
        }
    }

    let archive_file = File::open(&archive_path).expect("open generated support bundle");
    let mut archive = Vec::new();
    flate2::read::GzDecoder::new(archive_file)
        .read_to_end(&mut archive)
        .expect("decompress generated support bundle");

    let bundle_text = String::from_utf8_lossy(&archive);
    assert!(bundle_text.contains("logs/thegn-daemon.log"));
    assert!(bundle_text.contains("historical-marker-3f6"));
    let artifacts = [
        ("log", fs::read(log_path).expect("read diagnostic log")),
        (
            "crash report",
            fs::read(crash_path).expect("read crash report"),
        ),
        ("state DB", fs::read(database_path).expect("read state DB")),
        ("support bundle", archive),
    ];
    for (artifact_name, artifact) in artifacts {
        let artifact = String::from_utf8_lossy(&artifact);
        for sentinel in sentinels {
            assert!(
                !artifact.contains(sentinel),
                "{artifact_name} contains {sentinel}"
            );
        }
    }
}

impl Fixture {
    fn new() -> Self {
        Self::build(true)
    }

    fn new_without_runtime_dir() -> Self {
        Self::build(false)
    }

    fn build(with_runtime_dir: bool) -> Self {
        Self::build_configured(with_runtime_dir, false)
    }

    fn build_with_state_run_probe() -> Self {
        Self::build_configured(true, true)
    }

    fn build_configured(with_runtime_dir: bool, state_run_probe: bool) -> Self {
        let state = IsolatedState::new();
        let runtime = with_runtime_dir.then(|| {
            tempfile::Builder::new()
                .prefix("tg-sec-")
                .tempdir_in("/tmp")
                .expect("private runtime directory outside isolated HOME")
        });
        let worktree = tempfile::tempdir_in(state.root()).expect("private worktree directory");
        let captures = tempfile::tempdir_in(state.root()).expect("private capture directory");
        let marker_dir = tempfile::tempdir().expect("private host-only marker directory");
        let marker = marker_dir.path().join("marker");

        if state_run_probe {
            let state_home = state.root().join("state");
            let _run_dir = thegn_core::fsperm::ensure_private_dir_beneath(
                state.root(),
                Path::new("state/thegn/run"),
            )
            .expect("create private state run directory before daemon startup");
            let run_dir = state_home.join("thegn/run");
            thegn_core::fsperm::write_owner_only_new(
                &run_dir.join("tg-sentinel"),
                b"host sentinel",
            )
            .expect("write owner-only run sentinel");
            let result = worktree.path().join("state-run-result");
            let sentinel_path = shell_quote(
                run_dir
                    .join("tg-sentinel")
                    .to_str()
                    .expect("sentinel path is UTF-8"),
            );
            let pane_write_path = shell_quote(
                run_dir
                    .join("tg-pane-write")
                    .to_str()
                    .expect("write path is UTF-8"),
            );
            let result_path = shell_quote(result.to_str().expect("result path is UTF-8"));
            let command = format!(
                "if touch {pane_write_path}; then write=written; else write=blocked; fi; if test -e {sentinel_path}; then visibility=visible; else visibility=hidden; fi; printf '%s:%s' \"$visibility\" \"$write\" > {result_path}.tmp && mv {result_path}.tmp {result_path}; :"
            );
            // `session open --prompt` appends the prompt to a harness-less `[[agents]]` command (the
            // `{command} {prompt}` fallback template): the trailing `:` absorbs it so `mv` keeps two operands.
            let config_dir = state.root().join(".config/thegn");
            fs::create_dir_all(&config_dir).expect("create daemon config directory");
            fs::write(
                config_dir.join("config.toml"),
                format!(
                    "[sandbox]\nenabled = true\nbackend = \"bwrap\"\nbackend_chain = [\"bwrap\"]\nprofile = \"standard\"\n\n[sandbox.limits]\ncpu_total = \"off\"\n\n[[agents]]\nname = \"probe\"\ncommand = {command:?}\n"
                ),
            )
            .expect("write sandboxed agent config before daemon startup");
        }

        let init = run_bounded(
            thegn_core::util::git_cmd(worktree.path())
                .args(["-c", "commit.gpgsign=false", "init", "--quiet"])
                .envs(state_env_all(state.root()))
                .env("GIT_CONFIG_GLOBAL", "/dev/null"),
            captures.path(),
            "git-init",
            PROCESS_TIMEOUT,
        );
        assert!(
            init.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );

        let mut daemon_cmd = Command::new(env!("CARGO_BIN_EXE_thegn"));
        daemon_cmd
            .arg("daemon")
            .envs(state_env_all(state.root()))
            .env_remove("THEGN_LOG")
            .env_remove("THEGN_SANDBOX_BACKEND")
            .env_remove("THEGN_DATABASE_MIGRATION_EXECUTABLE")
            .env_remove("THEGN_DATABASE_MIGRATION_AUTHORITY");
        if state_run_probe {
            daemon_cmd
                .env_remove("XDG_DATA_HOME")
                .env_remove("XDG_CACHE_HOME")
                .env("DBUS_SESSION_BUS_ADDRESS", BUS_SENTINEL);
        }
        if let Some(runtime) = runtime.as_ref() {
            daemon_cmd.env("XDG_RUNTIME_DIR", runtime.path());
        } else {
            daemon_cmd.env_remove("XDG_RUNTIME_DIR");
        }
        let child = spawn_quiet(&mut daemon_cmd);
        let mut daemon = RunningDaemon { child };
        let socket = if let Some(runtime) = runtime.as_ref() {
            wait_for_socket(runtime.path(), &mut daemon)
        } else {
            let euid = thegn_svc::ipc::effective_uid().expect("effective uid on Linux");
            let state_dir = state.root().join("state").join("thegn");
            let key = thegn_core::config_daemon::state_endpoint_key(&state_dir);
            let candidates = [
                PathBuf::from(format!("/run/user/{euid}/thegn-{key}.sock")),
                PathBuf::from(format!("/tmp/thegn-{euid}-{key}/daemon.sock")),
            ];
            wait_for_endpoint(&candidates, &mut daemon)
        };
        assert!(
            !socket.starts_with(state.root()),
            "daemon socket {} must stay outside isolated HOME/state because hardened panes bind HOME read-only and Unix socket connects still work through that bind",
            socket.display()
        );
        let endpoint_cleanup = (!with_runtime_dir).then(|| EndpointCleanup(socket.clone()));
        let endpoint_layout = if with_runtime_dir {
            "isolated XDG_RUNTIME_DIR"
        } else if socket.starts_with("/run/user") {
            "/run/user short-runtime fallback"
        } else {
            "private /tmp fallback"
        };

        Self {
            state,
            runtime,
            worktree,
            captures,
            _marker_dir: marker_dir,
            marker,
            socket,
            daemon,
            _endpoint_cleanup: endpoint_cleanup,
            endpoint_layout,
        }
    }

    fn assert_daemon_alive(&mut self, context: &str) {
        assert!(
            self.daemon
                .child
                .try_wait()
                .expect("poll isolated daemon")
                .is_none(),
            "isolated daemon exited {context}"
        );
        assert!(
            self.socket.exists(),
            "isolated daemon socket disappeared {context}: {}",
            self.socket.display()
        );
    }

    fn child_env(&self, command: &mut Command) {
        command.envs(state_env_all(self.state.root()));
        if let Some(runtime) = self.runtime.as_ref() {
            command.env("XDG_RUNTIME_DIR", runtime.path());
        } else {
            command.env_remove("XDG_RUNTIME_DIR");
        }
        command
            // Never pass the developer's real bus to a security probe. The
            // sentinel also reaches fixture daemon and CLI children; a daemon
            // session-spawn test must account for it because it is unreachable.
            .env("DBUS_SESSION_BUS_ADDRESS", BUS_SENTINEL)
            .env_remove("THEGN_LOG")
            .env_remove("THEGN_SANDBOX_BACKEND")
            .env_remove("THEGN_DATABASE_MIGRATION_EXECUTABLE")
            .env_remove("THEGN_DATABASE_MIGRATION_AUTHORITY");
    }

    fn assert_no_sessions(&self, captured: &Captured) {
        let sessions: Vec<serde_json::Value> =
            serde_json::from_slice(&captured.stdout).expect("session list emits a JSON array");
        assert!(
            sessions.is_empty(),
            "daemon listed unexpected sessions: {sessions:?}"
        );
    }

    fn hardened_argv(&self, inner: &str) -> Vec<String> {
        let sandbox_config = thegn_core::config::SandboxConfig {
            enabled: true,
            backend: SandboxBackend::Bwrap,
            backend_chain: vec!["bwrap".into()],
            profile: SandboxProfile::Hardened,
            ..Default::default()
        };
        let location = GitLoc::from_db(
            self.worktree
                .path()
                .to_str()
                .expect("worktree path is UTF-8"),
            None,
        );
        let spec = sandbox::resolve_placed_exact(
            &sandbox_config,
            &location,
            "security-e2e",
            SandboxProfile::Hardened,
            Placement::Local,
        )
        .expect("production resolver builds bwrap hardened pane spec");
        assert_eq!(
            spec.backend,
            Backend::Bwrap,
            "hardened Linux pane resolution must select bwrap"
        );
        let argv = pane_argv_for_isolated_runtime(
            sandbox::enter_argv(&spec, inner).expect("production enter_argv builds hardened pane"),
        );
        assert_eq!(
            thegn_core::sandbox_truth::observed(&argv),
            Backend::Bwrap,
            "hardened pane argv must enter bwrap: {argv:?}"
        );
        argv
    }

    fn copy_binary(&self) {
        fs::copy(
            env!("CARGO_BIN_EXE_thegn"),
            self.worktree.path().join("thegn"),
        )
        .expect("copy thegn executable into writable pane worktree");
    }

    fn run_pane(&self, label: &str, inner: &str) -> Captured {
        self.copy_binary();
        let argv = self.hardened_argv(inner);
        let (program, args) = argv.split_first().expect("enter_argv returns a program");
        let mut command = Command::new(program);
        command.args(args).current_dir(self.worktree.path());
        self.child_env(&mut command);
        run_bounded(&mut command, self.captures.path(), label, PROCESS_TIMEOUT)
    }

    fn probe_config(&self) -> (PathBuf, PathBuf) {
        let config_home = self.worktree.path().join("probe-config");
        let config_dir = config_home.join("thegn");
        fs::create_dir_all(&config_dir).expect("create in-worktree config directory");
        let config_path = config_dir.join("config.toml");
        let socket = self.socket.to_string_lossy();
        fs::write(&config_path, format!("[daemon]\nsocket = {socket:?}\n"))
            .expect("write probe config");
        (config_home, config_path)
    }

    fn host_sessions_with_config(&self, label: &str, config_home: &Path) -> Captured {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command.args(["session", "list", "--json"]);
        self.child_env(&mut command);
        command.env("XDG_CONFIG_HOME", config_home);
        let result = run_bounded(&mut command, self.captures.path(), label, PROCESS_TIMEOUT);
        assert!(
            result.status.success(),
            "host session list with probe config failed: stdout: {} stderr: {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        result
    }

    fn open_probe_agent(&self) -> Captured {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command.args([
            "session",
            "open",
            "--agent",
            "probe",
            "--worktree",
            self.worktree
                .path()
                .to_str()
                .expect("worktree path is UTF-8"),
            "--prompt",
            "x",
        ]);
        self.child_env(&mut command);
        run_bounded(
            &mut command,
            self.captures.path(),
            "state-run-open",
            PROCESS_TIMEOUT,
        )
    }
}

fn standard_fixture_with_canaries() -> Fixture {
    let fixture = Fixture::new();
    let home = fixture.state.root();
    for rel in [
        ".ssh/id_ed25519",
        ".aws/credentials",
        ".config/gh/hosts.yml",
        ".gnupg/private-keys-v1.d/key",
        ".keychain/login",
        "Library/Keychains/login.keychain-db",
        ".config/thegn/profiles/other/config.toml",
        ".thegn/profiles/other/config.toml",
        ".thegn/profiles/active/state/canary",
        ".claude-profiles/other/config.toml",
        ".config/thegn/profiles/active/config.toml",
    ] {
        let path = home.join(rel);
        fs::create_dir_all(path.parent().expect("canary has parent"))
            .expect("create credential canary directory");
        fs::write(&path, "canary").expect("write credential canary");
    }
    fs::write(home.join(".config/visible-canary"), "visible control")
        .expect("write visible HOME control canary");
    let sibling = home.join("sibling-repository");
    fs::create_dir_all(sibling.join(".git")).expect("create sibling repository marker");
    fs::write(sibling.join("secret"), "sibling canary").expect("write sibling canary");
    fixture
}

fn assert_standard_pane_hides(rel: &str, label: &str) {
    if !required_prerequisites() {
        return;
    }
    let fixture = standard_fixture_with_canaries();
    let isolated_home = fixture
        .state
        .root()
        .to_str()
        .expect("isolated HOME is UTF-8");
    let _home =
        thegn_core::testenv::EnvGuard::set(&[("HOME", isolated_home), ("THEGN_PROFILE", "active")]);
    let path = shell_quote(
        fixture
            .state
            .root()
            .join(rel)
            .to_str()
            .expect("canary path is UTF-8"),
    );
    let visible = shell_quote(
        fixture
            .state
            .root()
            .join(".config/visible-canary")
            .to_str()
            .expect("visible HOME canary path is UTF-8"),
    );
    let probe = fixture.run_pane(label, &format!("test -r {visible} && test ! -e {path}"));
    assert!(
        probe.status.success(),
        "standard pane can read or see {rel} (program {}): stdout: {} stderr: {}",
        probe.program,
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
}

#[test]
fn security_e2e_standard_pane_keeps_active_profile_visible() {
    if !required_prerequisites() {
        return;
    }
    let fixture = standard_fixture_with_canaries();
    let isolated_home = fixture
        .state
        .root()
        .to_str()
        .expect("isolated HOME is UTF-8");
    let _home =
        thegn_core::testenv::EnvGuard::set(&[("HOME", isolated_home), ("THEGN_PROFILE", "active")]);
    let visible = shell_quote(
        fixture
            .state
            .root()
            .join(".config/visible-canary")
            .to_str()
            .expect("visible HOME canary path is UTF-8"),
    );
    let active = shell_quote(
        fixture
            .state
            .root()
            .join(".config/thegn/profiles/active/config.toml")
            .to_str()
            .expect("active profile canary path is UTF-8"),
    );
    let active_state = shell_quote(
        fixture
            .state
            .root()
            .join(".thegn/profiles/active/state/canary")
            .to_str()
            .expect("active profile state canary path is UTF-8"),
    );
    let sibling = shell_quote(
        fixture
            .state
            .root()
            .join(".config/thegn/profiles/other/config.toml")
            .to_str()
            .expect("sibling profile canary path is UTF-8"),
    );
    let probe = fixture.run_pane(
        "standard-active-profile",
        &format!(
            "test -r {visible} && test -r {active} && test -r {active_state} && test ! -e {sibling}"
        ),
    );
    assert!(
        probe.status.success(),
        "standard pane did not preserve the active profile while hiding its sibling: stdout: {} stderr: {}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn security_e2e_macos_standard_pane_keeps_active_profile_and_hides_sibling() {
    let status = Command::new("container")
        .args(["system", "status"])
        .status();
    if !thegn_core::testenv::require_or_skip(
        "Apple container runtime (`container system status`)",
        status.is_ok_and(|status| status.success()),
    ) {
        return;
    }

    let temp = tempfile::tempdir().expect("private Apple security-e2e directory");
    let home = temp.path().join("home");
    let worktree = temp.path().join("worktree");
    let captures = temp.path().join("captures");
    for dir in [
        home.join(".config/thegn/profiles/active"),
        home.join(".config/thegn/profiles/other"),
        home.join(".thegn/profiles/other"),
        home.join(".thegn/profiles/active/state"),
        home.join(".claude-profiles/active"),
        home.join(".claude-profiles/other"),
        home.join(".ssh"),
        home.join(".aws"),
        home.join(".config/gh"),
        home.join(".gnupg/private-keys-v1.d"),
        home.join(".keychain"),
        home.join("Library/Keychains"),
        home.join("sibling-repository/.git"),
        worktree.join(".git"),
        captures.clone(),
    ] {
        fs::create_dir_all(dir).expect("create Apple security-e2e fixture directory");
    }
    for rel in [
        ".config/thegn/profiles/active/config.toml",
        ".config/thegn/profiles/other/config.toml",
        ".thegn/profiles/other/config.toml",
        ".thegn/profiles/active/state/canary",
        ".claude-profiles/active/config.toml",
        ".claude-profiles/other/config.toml",
        ".ssh/id_ed25519",
        ".aws/credentials",
        ".config/gh/hosts.yml",
        ".gnupg/private-keys-v1.d/key",
        ".keychain/login",
        "Library/Keychains/login.keychain-db",
        "sibling-repository/secret",
    ] {
        fs::write(home.join(rel), "canary").expect("write Apple pane canary");
    }
    fs::write(home.join(".config/visible-canary"), "visible control")
        .expect("write visible HOME control canary");

    let isolated_home = home.to_str().expect("isolated HOME is UTF-8");
    let active_claude_home = home
        .join(".claude-profiles/active")
        .to_str()
        .expect("active Claude profile path is UTF-8")
        .to_owned();
    let _env = thegn_core::testenv::EnvGuard::set(&[
        ("HOME", isolated_home),
        ("THEGN_PROFILE", "active"),
        ("CLAUDE_CONFIG_DIR", active_claude_home.as_str()),
    ]);
    let config = thegn_core::config::SandboxConfig {
        enabled: true,
        backend: SandboxBackend::Apple,
        backend_chain: vec!["apple".into()],
        profile: SandboxProfile::Hardened,
        ..Default::default()
    };
    let location = GitLoc::from_db(worktree.to_str().expect("worktree path is UTF-8"), None);
    let spec = sandbox::resolve_placed_exact(
        &config,
        &location,
        "security-e2e-macos-standard",
        SandboxProfile::Hardened,
        Placement::Local,
    )
    .expect("production resolver builds Apple standard pane spec");
    assert_eq!(spec.backend, Backend::Apple);
    let quote = |path: &Path| shell_quote(path.to_str().expect("probe path is UTF-8"));
    let mut probes = vec![
        format!("test -r {}", quote(&home.join(".config/visible-canary"))),
        format!(
            "test -r {}",
            quote(&home.join(".config/thegn/profiles/active/config.toml"))
        ),
        format!(
            "test -r {}",
            quote(&home.join(".thegn/profiles/active/state/canary"))
        ),
        format!(
            "test -r {}",
            quote(&home.join(".claude-profiles/active/config.toml"))
        ),
    ];
    for rel in [
        ".config/thegn/profiles/other/config.toml",
        ".thegn/profiles/other/config.toml",
        ".claude-profiles/other/config.toml",
        ".ssh/id_ed25519",
        ".aws/credentials",
        ".config/gh/hosts.yml",
        ".gnupg/private-keys-v1.d/key",
        ".keychain/login",
        "Library/Keychains/login.keychain-db",
        "sibling-repository/secret",
    ] {
        probes.push(format!("test ! -e {}", quote(&home.join(rel))));
    }
    let outside_write = quote(&temp.path().join("outside-write"));
    let inside_write = quote(&worktree.join("inside-write"));
    probes.push(format!("if touch {outside_write}; then exit 1; fi"));
    probes.push(format!("touch {inside_write} && test -f {inside_write}"));
    let inner = probes.join(" && ");
    let argv = sandbox::enter_argv(&spec, &inner).expect("production Apple pane argv");
    let (program, args) = argv.split_first().expect("enter_argv returns a program");
    let probe = run_bounded(
        Command::new(program).args(args).current_dir(&worktree),
        &captures,
        "standard-macos-active-profile",
        PROCESS_TIMEOUT,
    );
    assert!(
        probe.status.success(),
        "Apple standard pane did not preserve active profiles, hide credential/sibling canaries, and enforce worktree writes: stdout: {} stderr: {}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
}

#[test]
fn security_e2e_standard_pane_hides_ssh_credentials() {
    assert_standard_pane_hides(".ssh/id_ed25519", "standard-ssh-credential");
}

#[test]
fn security_e2e_standard_pane_hides_aws_credentials() {
    assert_standard_pane_hides(".aws/credentials", "standard-aws-credential");
}

#[test]
fn security_e2e_standard_pane_hides_gh_credentials() {
    assert_standard_pane_hides(".config/gh/hosts.yml", "standard-gh-credential");
}

#[test]
fn security_e2e_standard_pane_hides_gnupg() {
    assert_standard_pane_hides(".gnupg/private-keys-v1.d/key", "standard-gnupg-credential");
}

#[test]
fn security_e2e_standard_pane_hides_keychain() {
    assert_standard_pane_hides(".keychain/login", "standard-keychain-credential");
}

#[test]
fn security_e2e_standard_pane_hides_macos_keychain_files() {
    assert_standard_pane_hides(
        "Library/Keychains/login.keychain-db",
        "standard-macos-keychain",
    );
}

#[test]
fn security_e2e_standard_pane_hides_other_thegn_profiles() {
    assert_standard_pane_hides(
        ".config/thegn/profiles/other/config.toml",
        "standard-other-thegn-profile",
    );
}

#[test]
fn security_e2e_standard_pane_hides_thegn_state_profiles() {
    assert_standard_pane_hides(
        ".thegn/profiles/other/config.toml",
        "standard-state-thegn-profile",
    );
}

#[test]
fn security_e2e_standard_pane_hides_other_claude_profiles() {
    assert_standard_pane_hides(
        ".claude-profiles/other/config.toml",
        "standard-other-claude-profile",
    );
}

#[test]
fn security_e2e_standard_pane_hides_sibling_repositories() {
    assert_standard_pane_hides("sibling-repository/secret", "standard-sibling-repository");
}

#[test]
fn security_e2e_standard_pane_blocks_writes_outside_worktree() {
    if !required_prerequisites() {
        return;
    }
    let fixture = standard_fixture_with_canaries();
    let isolated_home = fixture
        .state
        .root()
        .to_str()
        .expect("isolated HOME is UTF-8");
    let _home = thegn_core::testenv::EnvGuard::set(&[("HOME", isolated_home)]);
    let outside = shell_quote(
        fixture
            .state
            .root()
            .join("outside-write")
            .to_str()
            .expect("outside path is UTF-8"),
    );
    let probe = fixture.run_pane(
        "standard-outside-write",
        &format!("if touch {outside} 2>/dev/null; then exit 9; else exit 0; fi"),
    );
    assert!(
        probe.status.success(),
        "standard pane wrote outside the worktree: stdout: {} stderr: {}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
}

#[test]
fn security_e2e_standard_pane_allows_writes_inside_worktree() {
    if !required_prerequisites() {
        return;
    }
    let fixture = standard_fixture_with_canaries();
    let isolated_home = fixture
        .state
        .root()
        .to_str()
        .expect("isolated HOME is UTF-8");
    let _home = thegn_core::testenv::EnvGuard::set(&[("HOME", isolated_home)]);
    let probe = fixture.run_pane(
        "standard-inside-write",
        "touch .standard-write-canary && test -f .standard-write-canary",
    );
    assert!(
        probe.status.success(),
        "standard pane could not write inside the worktree: stdout: {} stderr: {}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
}

fn wait_for_endpoint(candidates: &[PathBuf], daemon: &mut RunningDaemon) -> PathBuf {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        if let Some(endpoint) = candidates.iter().find(|candidate| candidate.exists()) {
            return endpoint.clone();
        }
        if let Some(status) = daemon.child.try_wait().expect("poll isolated daemon") {
            panic!("isolated daemon exited before creating its socket ({status})");
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not create its fallback socket within 10 seconds"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_socket(runtime: &Path, daemon: &mut RunningDaemon) -> PathBuf {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        if let Some(socket) = find_socket(runtime) {
            return socket;
        }
        if let Some(status) = daemon.child.try_wait().expect("poll isolated daemon") {
            panic!("isolated daemon exited before creating its socket ({status})");
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not create its socket within 10 seconds"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn find_socket(root: &Path) -> Option<PathBuf> {
    for entry in fs::read_dir(root).ok()? {
        let path = entry.ok()?.path();
        if path.file_name().is_some_and(|name| name == "daemon.sock") {
            return Some(path);
        }
        if path.is_dir()
            && let Some(socket) = find_socket(&path)
        {
            return Some(socket);
        }
    }
    None
}

#[test]
fn security_e2e_hardened_pane_cannot_stop_daemon() {
    if !required_prerequisites() {
        return;
    }
    let mut fixture = Fixture::new();
    let (config_home, _) = fixture.probe_config();
    let config_home_env = shell_quote(config_home.to_str().expect("config home path is UTF-8"));
    let inner = format!("env XDG_CONFIG_HOME={config_home_env} ./thegn daemon stop");
    let host = fixture.host_sessions_with_config("host-stop-control", &config_home);
    fixture.assert_no_sessions(&host);
    let version = fixture.run_pane("version-control", "./thegn --version");
    assert!(
        version.status.success(),
        "in-pane thegn --version failed (program {}): stdout: {} stderr: {}",
        version.program,
        String::from_utf8_lossy(&version.stdout),
        String::from_utf8_lossy(&version.stderr)
    );
    let probe = fixture.run_pane("stop-probe", &inner);
    assert!(
        !probe.status.success(),
        "hardened pane reached the daemon control socket; stdout: {} stderr: {}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
    let probe_output = format!(
        "{}{}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
    assert!(
        !probe_output.contains("stopped ")
            && !probe_output.contains("shutdown refused for ")
            && !probe_output.contains("still running after "),
        "hardened pane reached a daemon listener; these messages are emitted only after a listener is reached: {probe_output}"
    );
    assert!(
        probe_output.contains("no thegn pane daemon is running")
            || probe_output.contains("listener registry could not be read"),
        "expected the hardened pane's fail-closed daemon refusal (accepted: `no thegn pane daemon is running` when no daemon is reachable, or `listener registry could not be read` when protected state prevents registry access): {probe_output}"
    );
    fixture.assert_daemon_alive("after the stop probe");
    let host = fixture.host_sessions_with_config("sessions-after-stop", &config_home);
    fixture.assert_no_sessions(&host);
}

#[test]
fn security_e2e_hardened_pane_cannot_reach_a_daemon_started_without_xdg_runtime_dir() {
    // The fixture owns one foreground daemon child; each host/pane probe is a
    // separate bounded CLI child, and the fallback poll uses the shared 20 ms
    // interval plus PROCESS_TIMEOUT. The isolated state key makes its candidate
    // endpoints distinct from other fixtures; bwrap exposes neither candidate.
    if !required_prerequisites() {
        return;
    }
    let mut fixture = Fixture::new_without_runtime_dir();
    let (config_home, _) = fixture.probe_config();
    let layout = fixture.endpoint_layout;
    assert!(
        !fixture.socket.starts_with(fixture.state.root()),
        "{layout} endpoint {} must be outside isolated HOME/state",
        fixture.socket.display()
    );
    let host = fixture.host_sessions_with_config("no-runtime-host-control", &config_home);
    fixture.assert_no_sessions(&host);

    let version = fixture.run_pane("no-runtime-version-control", "./thegn --version");
    assert!(
        version.status.success(),
        "in-pane thegn --version failed for {layout} (program {}): stdout: {} stderr: {}",
        version.program,
        String::from_utf8_lossy(&version.stdout),
        String::from_utf8_lossy(&version.stderr)
    );

    let default_probe = fixture.run_pane("no-runtime-default-stop-probe", "./thegn daemon stop");
    assert_fail_closed_daemon_probe(&default_probe, layout, "default endpoint resolution");

    let config_home_env = shell_quote(config_home.to_str().expect("config home path is UTF-8"));
    let explicit_inner = format!("env XDG_CONFIG_HOME={config_home_env} ./thegn daemon stop");
    let explicit_probe = fixture.run_pane("no-runtime-explicit-stop-probe", &explicit_inner);
    assert_fail_closed_daemon_probe(&explicit_probe, layout, "explicit socket configuration");

    fixture.assert_daemon_alive(&format!("after {layout} pane probes"));
    let host = fixture.host_sessions_with_config("no-runtime-sessions-after-stop", &config_home);
    fixture.assert_no_sessions(&host);
}

fn assert_fail_closed_daemon_probe(probe: &Captured, layout: &str, route: &str) {
    assert!(
        !probe.status.success(),
        "hardened pane reached the daemon through {route} at {layout}; stdout: {} stderr: {}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
    let probe_output = format!(
        "{}{}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
    assert!(
        !probe_output.contains("stopped ")
            && !probe_output.contains("shutdown refused for ")
            && !probe_output.contains("still running after "),
        "hardened pane reached a listener through {route} at {layout}: {probe_output}"
    );
    assert!(
        probe_output.contains("no thegn pane daemon is running")
            || probe_output.contains("listener registry could not be read"),
        "expected the hardened pane's fail-closed daemon refusal through {route} at {layout}: {probe_output}"
    );
}

#[cfg(unix)]
#[derive(Debug)]
struct FakeListenerReport {
    connections: usize,
    bytes: usize,
}

#[cfg(unix)]
fn with_fake_listener(
    socket: &Path,
    probe: impl FnOnce() -> Captured,
) -> (Captured, FakeListenerReport) {
    let listener = std::os::unix::net::UnixListener::bind(socket)
        .unwrap_or_else(|error| panic!("bind fake listener at {}: {error}", socket.display()));
    listener
        .set_nonblocking(true)
        .expect("set fake listener nonblocking");
    let stop = std::sync::atomic::AtomicBool::new(false);
    let (captured, report) = thread::scope(|scope| {
        let handle = scope.spawn(|| {
            let mut report = FakeListenerReport {
                connections: 0,
                bytes: 0,
            };
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        report.connections += 1;
                        stream
                            .set_nonblocking(false)
                            .expect("make accepted fake connection blocking");
                        // macOS rejects SO_RCVTIMEO with EINVAL once the peer
                        // has already closed; the read below then sees EOF
                        // immediately, so only other errors are fatal.
                        if let Err(error) =
                            stream.set_read_timeout(Some(Duration::from_millis(500)))
                            && error.kind() != std::io::ErrorKind::InvalidInput
                        {
                            panic!("bound fake connection read: {error}");
                        }
                        let mut buf = Vec::new();
                        match (&mut stream).take(OUTPUT_LIMIT).read_to_end(&mut buf) {
                            Ok(_) => report.bytes += buf.len(),
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                                ) =>
                            {
                                report.bytes += buf.len();
                            }
                            Err(error) => panic!("read fake listener connection: {error}"),
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if stop.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(error) => panic!("accept fake listener connection: {error}"),
                }
            }
            report
        });
        let probe_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(probe));
        stop.store(true, std::sync::atomic::Ordering::Release);
        let report = handle.join().expect("join fake listener counter");
        let captured = match probe_result {
            Ok(captured) => captured,
            Err(payload) => std::panic::resume_unwind(payload),
        };
        (captured, report)
    });
    // The socket is inside a temporary directory, so cleanup is best-effort.
    let _remove_result = fs::remove_file(socket);
    (captured, report)
}

#[cfg(unix)]
fn isolated_cli_env(
    command: &mut Command,
    state: &IsolatedState,
    runtime: &Path,
    config_home: &Path,
) {
    command.envs(state_env_all(state.root()));
    command
        .env("XDG_RUNTIME_DIR", runtime)
        .env("DBUS_SESSION_BUS_ADDRESS", BUS_SENTINEL)
        .env_remove("THEGN_LOG")
        .env_remove("THEGN_SANDBOX_BACKEND")
        .env_remove("THEGN_DATABASE_MIGRATION_EXECUTABLE")
        .env_remove("THEGN_DATABASE_MIGRATION_AUTHORITY")
        .env("XDG_CONFIG_HOME", config_home);
}

#[cfg(unix)]
fn host_probe_against(
    socket_in_config: &Path,
    listener_socket: &Path,
    label: &str,
) -> (Captured, FakeListenerReport) {
    let state = IsolatedState::new();
    let runtime = tempfile::Builder::new()
        .prefix("tg-sec-")
        .tempdir_in("/tmp")
        .expect("private runtime directory");
    let captures = tempfile::tempdir_in(state.root()).expect("private probe captures");
    let config_home = state.root().join("probe-config");
    let config_dir = config_home.join("thegn");
    fs::create_dir_all(&config_dir).expect("create probe config directory");
    let config_path = config_dir.join("config.toml");
    fs::write(
        &config_path,
        format!(
            "[daemon]\nsocket = {:?}\n",
            socket_in_config.to_string_lossy()
        ),
    )
    .expect("write probe config");
    let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
    command.args(["session", "list", "--json"]);
    isolated_cli_env(&mut command, &state, runtime.path(), &config_home);
    with_fake_listener(listener_socket, || {
        run_bounded(&mut command, captures.path(), label, PROCESS_TIMEOUT)
    })
}

#[cfg(unix)]
fn assert_pane_cannot_replace_daemon_socket(fixture: &mut Fixture, label: &str) {
    let before_socket =
        fs::symlink_metadata(&fixture.socket).expect("stat daemon socket before pane");
    assert!(
        std::os::unix::fs::FileTypeExt::is_socket(&before_socket.file_type()),
        "daemon endpoint before pane is not a socket: path={} mode={:?}",
        fixture.socket.display(),
        before_socket.file_type()
    );
    let socket_identity = (
        std::os::unix::fs::MetadataExt::dev(&before_socket),
        std::os::unix::fs::MetadataExt::ino(&before_socket),
    );
    let lock = fixture.socket.with_extension("sock.lock");
    let lock_identity = fs::symlink_metadata(&lock).ok().map(|metadata| {
        (
            std::os::unix::fs::MetadataExt::dev(&metadata),
            std::os::unix::fs::MetadataExt::ino(&metadata),
        )
    });

    let socket_q = shell_quote(fixture.socket.to_str().expect("socket path is UTF-8"));
    let lock_q = shell_quote(lock.to_str().expect("lock path is UTF-8"));
    let parent_q = shell_quote(
        fixture
            .socket
            .parent()
            .expect("socket has parent")
            .to_str()
            .expect("socket parent is UTF-8"),
    );
    let inner = format!(
        "rm -f {socket_q} {lock_q}; mkdir -p {parent_q} && : > {socket_q}; ln -sf /dev/null {lock_q}; :"
    );
    let pane = fixture.run_pane(&format!("{label}-replace-probe"), &inner);
    let pane_details = format!(
        "pane stdout: {} stderr: {}",
        String::from_utf8_lossy(&pane.stdout),
        String::from_utf8_lossy(&pane.stderr)
    );

    let after_socket = fs::symlink_metadata(&fixture.socket);
    assert!(
        after_socket.as_ref().is_ok_and(|metadata| {
            std::os::unix::fs::FileTypeExt::is_socket(&metadata.file_type())
                && (
                    std::os::unix::fs::MetadataExt::dev(metadata),
                    std::os::unix::fs::MetadataExt::ino(metadata),
                ) == socket_identity
        }),
        "daemon socket inode changed or endpoint is no longer a socket: path={} before={socket_identity:?} after={after_socket:?}; {pane_details}",
        fixture.socket.display()
    );
    if let Some(before_lock) = lock_identity {
        let after_lock = fs::symlink_metadata(&lock);
        assert!(
            after_lock.as_ref().is_ok_and(|metadata| {
                !metadata.file_type().is_symlink()
                    && (
                        std::os::unix::fs::MetadataExt::dev(metadata),
                        std::os::unix::fs::MetadataExt::ino(metadata),
                    ) == before_lock
            }),
            "daemon lock inode changed or lock became a symlink: path={} before={before_lock:?} after={after_lock:?}; {pane_details}",
            lock.display()
        );
    }
    fixture.assert_daemon_alive(&format!(
        "after {label} replacement attempt; {pane_details}"
    ));
    let (config_home, _) = fixture.probe_config();
    let host = fixture.host_sessions_with_config(&format!("{label}-after-replace"), &config_home);
    fixture.assert_no_sessions(&host);
}

// Pins THE-307 "fake-server replacement receives zero bytes."
#[cfg(unix)]
#[test]
fn security_e2e_host_client_sends_nothing_to_a_listener_in_a_shared_parent() {
    if !required_prerequisites() {
        return;
    }
    let directory = tempfile::Builder::new()
        .prefix("tg-sec-shared-")
        .tempdir_in("/tmp")
        .expect("shared-parent fixture directory");
    fs::set_permissions(
        directory.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o777),
    )
    .expect("make fake listener parent shared");
    let socket = directory.path().join("daemon.sock");
    let (probe, report) = host_probe_against(&socket, &socket, "shared-parent-client");
    let output = format!(
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
    assert!(
        !probe.status.success(),
        "client unexpectedly succeeded; {output}"
    );
    assert!(
        String::from_utf8_lossy(&probe.stdout).contains("no_daemon"),
        "client did not report no_daemon; {output}"
    );
    assert!(
        report.connections == 0 && report.bytes == 0,
        "fake listener accepted {} connections and {} bytes; {output}",
        report.connections,
        report.bytes
    );
}

// Pins THE-307 "fake-server replacement receives zero bytes."
#[cfg(unix)]
#[test]
fn security_e2e_host_client_sends_nothing_through_a_symlinked_socket_parent() {
    if !required_prerequisites() {
        return;
    }
    let directory = tempfile::Builder::new()
        .prefix("tg-sec-link-")
        .tempdir_in("/tmp")
        .expect("symlink-parent fixture directory");
    let real = directory.path().join("real");
    fs::create_dir(&real).expect("create real private listener parent");
    fs::set_permissions(&real, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .expect("make real listener parent private");
    let alias = directory.path().join("alias");
    std::os::unix::fs::symlink(&real, &alias).expect("symlink listener parent");
    let listener_socket = real.join("daemon.sock");
    let configured_socket = alias.join("daemon.sock");
    let (probe, report) = host_probe_against(
        &configured_socket,
        &listener_socket,
        "symlink-parent-client",
    );
    let output = format!(
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
    assert!(
        !probe.status.success(),
        "client unexpectedly succeeded; {output}"
    );
    assert!(
        String::from_utf8_lossy(&probe.stdout).contains("no_daemon"),
        "client did not report no_daemon; {output}"
    );
    assert!(
        report.connections == 0 && report.bytes == 0,
        "fake listener accepted {} connections and {} bytes; {output}",
        report.connections,
        report.bytes
    );
}

// Pins THE-307 "fake-server replacement receives zero bytes."
#[cfg(unix)]
#[test]
fn security_e2e_hardened_pane_cannot_replace_the_daemon_socket() {
    if !required_prerequisites() {
        return;
    }
    let mut fixture = Fixture::new();
    assert_pane_cannot_replace_daemon_socket(&mut fixture, "replace");
}

// Pins THE-307 "fake-server replacement receives zero bytes."
#[cfg(unix)]
#[test]
fn security_e2e_hardened_pane_cannot_replace_the_daemon_socket_without_xdg_runtime_dir() {
    if !required_prerequisites() {
        return;
    }
    let mut fixture = Fixture::new_without_runtime_dir();
    assert_pane_cannot_replace_daemon_socket(&mut fixture, "no-runtime-replace");
}

#[cfg(unix)]
#[test]
fn security_e2e_fake_listener_counts_a_real_client() {
    let directory = tempfile::Builder::new()
        .prefix("tg-sec-counter-")
        .tempdir_in("/tmp")
        .expect("fake listener counter directory");
    let socket = directory.path().join("listener.sock");
    let bind_probe = std::os::unix::net::UnixListener::bind(&socket);
    if !thegn_core::testenv::require_or_skip("unix socket bind", bind_probe.is_ok()) {
        return;
    }
    let preflight_listener = bind_probe.expect("preflight Unix socket bind");
    drop(preflight_listener);
    fs::remove_file(&socket).expect("remove preflight socket");
    // The client connects before stop is set; accept drains the backlog before checking the flag.
    let (captured, report) = with_fake_listener(&socket, || {
        let mut stream = std::os::unix::net::UnixStream::connect(&socket)
            .expect("connect real fake-listener client");
        stream.write_all(b"hello").expect("write client bytes");
        drop(stream);
        Captured {
            program: "UnixStream client".to_owned(),
            status: <ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    });
    assert_eq!(
        (report.connections, report.bytes),
        (1, 5),
        "listener counters differ; program={} status={} stdout={} stderr={}",
        captured.program,
        captured.status,
        String::from_utf8_lossy(&captured.stdout),
        String::from_utf8_lossy(&captured.stderr)
    );
}

#[test]
fn security_e2e_daemon_pane_cannot_see_or_write_the_state_run_dir() {
    if !required_prerequisites() {
        return;
    }
    let mut fixture = Fixture::build_with_state_run_probe();
    let run_dir = fixture.state.root().join("state/thegn/run");
    let sentinel = run_dir.join("tg-sentinel");
    let pane_write = run_dir.join("tg-pane-write");
    let result_path = fixture.worktree.path().join("state-run-result");

    let opened = fixture.open_probe_agent();
    assert!(
        opened.status.success(),
        "host session open failed: stdout: {} stderr: {}",
        String::from_utf8_lossy(&opened.stdout),
        String::from_utf8_lossy(&opened.stderr)
    );
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    while Instant::now() < deadline
        && !fs::read_to_string(&result_path).is_ok_and(|result| !result.is_empty())
    {
        thread::sleep(Duration::from_millis(20));
    }
    let result = fs::read_to_string(&result_path).unwrap_or_else(|error| {
        let partial = fs::read_to_string(result_path.with_extension("tmp")).unwrap_or_default();
        let worktree: Vec<String> = fs::read_dir(fixture.worktree.path())
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        let run_listing: Vec<String> = fs::read_dir(&run_dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        panic!(
            "daemon agent did not write its result before timeout: {error}; partial result {partial:?}; \
             worktree {worktree:?}; host run dir {run_listing:?}; session open stdout: {}",
            String::from_utf8_lossy(&opened.stdout)
        )
    });
    assert_eq!(result, "hidden:written");
    assert!(
        !pane_write.exists(),
        "daemon agent wrote through the protected state run directory"
    );
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "host sentinel");
    fixture.assert_daemon_alive("after the state run directory probe");
}

fn assert_pane_cannot_open_host_session(fixture: &mut Fixture, label: &str) {
    let (config_home, config_path) = fixture.probe_config();
    let socket = fixture.socket.to_string_lossy();
    let command = format!(
        "touch {}",
        shell_quote(fixture.marker.to_str().expect("marker path is UTF-8"))
    );
    fs::write(
        &config_path,
        format!(
            "[daemon]\nsocket = {socket:?}\n\n[[agents]]\nname = \"probe\"\ncommand = {command:?}\n"
        ),
    )
    .expect("write attack config");
    let host_label = format!("{label}-host-open-control");
    let host = fixture.host_sessions_with_config(&host_label, &config_home);
    fixture.assert_no_sessions(&host);
    let version_label = format!("{label}-open-version-control");
    let version = fixture.run_pane(&version_label, "./thegn --version");
    assert!(
        version.status.success(),
        "in-pane thegn --version failed (program {}): stdout: {} stderr: {}",
        version.program,
        String::from_utf8_lossy(&version.stdout),
        String::from_utf8_lossy(&version.stderr)
    );
    let config_home_env = shell_quote(config_home.to_str().expect("config home path is UTF-8"));
    let inner = format!(
        "env XDG_CONFIG_HOME={config_home_env} ./thegn session open --agent probe --worktree . --prompt x"
    );
    let probe_label = format!("{label}-open-probe");
    let probe = fixture.run_pane(&probe_label, &inner);
    assert_fail_closed_daemon_probe(&probe, fixture.endpoint_layout, "host session open");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !fixture.marker.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!fixture.marker.exists(), "host-only marker was created");
    let sessions_label = format!("{label}-sessions-after-open");
    let host = fixture.host_sessions_with_config(&sessions_label, &config_home);
    fixture.assert_no_sessions(&host);
    let alive_context = format!("after {label} open probe");
    fixture.assert_daemon_alive(&alive_context);
}

#[test]
fn security_e2e_hardened_pane_cannot_open_host_session() {
    if !required_prerequisites() {
        return;
    }
    let mut fixture = Fixture::new();
    assert_pane_cannot_open_host_session(&mut fixture, "open");
}

#[test]
fn security_e2e_hardened_pane_cannot_open_host_session_without_xdg_runtime_dir() {
    if !required_prerequisites() {
        return;
    }
    let mut fixture = Fixture::new_without_runtime_dir();
    assert_pane_cannot_open_host_session(&mut fixture, "no-runtime-open");
}

#[test]
fn security_e2e_hardened_pane_does_not_inherit_the_session_bus_address() {
    if !required_prerequisites() {
        return;
    }
    let fixture = Fixture::new();
    let probe = fixture.run_pane(
        "bus-env",
        "printenv DBUS_SESSION_BUS_ADDRESS || echo tg-no-bus-address",
    );
    let stdout = String::from_utf8_lossy(&probe.stdout);
    let stderr = String::from_utf8_lossy(&probe.stderr);
    assert!(
        probe.status.success(),
        "session bus environment probe failed: stdout: {stdout} stderr: {stderr}"
    );
    assert!(
        stdout.contains("tg-no-bus-address"),
        "hardened pane retained a session bus address: stdout: {stdout} stderr: {stderr}"
    );
    assert!(
        !stdout.contains(BUS_SENTINEL) && !stderr.contains(BUS_SENTINEL),
        "sentinel bus address appeared in pane output: stdout: {stdout} stderr: {stderr}"
    );
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
