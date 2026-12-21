use std::collections::BTreeMap;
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
use thegn_core::testenv::{IsolatedState, state_env_all};

const PROCESS_TIMEOUT: Duration = Duration::from_secs(10);
const OUTPUT_LIMIT: u64 = 64 * 1024;
const BUS_SENTINEL: &str = "unix:path=/nonexistent/tg-stage-worker-bus-sentinel";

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
        if let Err(error) = self.child.kill()
            && error.kind() != std::io::ErrorKind::InvalidInput
        {
            let _write_result = writeln!(
                std::io::stderr().lock(),
                "stage_worker_commit_e2e: could not kill daemon during cleanup: {error}"
            );
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                Ok(None) => {
                    let _write_result = writeln!(
                        std::io::stderr().lock(),
                        "stage_worker_commit_e2e: daemon did not exit after kill within 2s"
                    );
                    return;
                }
                Err(error) => {
                    let _write_result = writeln!(
                        std::io::stderr().lock(),
                        "stage_worker_commit_e2e: could not poll daemon during cleanup: {error}"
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
        return thegn_core::testenv::require_or_skip("Linux bwrap stage-worker e2e", false);
    }
    let Some(path) = std::env::var_os("PATH") else {
        panic!("stage-worker e2e requires PATH to locate bwrap");
    };
    let Some(bwrap) = std::env::split_paths(&path)
        .map(|dir| dir.join("bwrap"))
        .find(|candidate| candidate.is_file())
    else {
        return thegn_core::testenv::require_or_skip("bwrap on PATH", false);
    };
    let probe_dir = tempfile::tempdir().expect("private bwrap probe directory");
    let probe = run_bounded(
        Command::new(bwrap).args(["--unshare-user", "--ro-bind", "/", "/", "true"]),
        probe_dir.path(),
        "userns-probe",
        PROCESS_TIMEOUT,
    );
    if !probe.status.success() {
        return thegn_core::testenv::require_or_skip("working bwrap user namespaces", false);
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
        "stage-worker-commit-e2e-prerequisite",
        SandboxProfile::Hardened,
        Placement::Local,
    )
    .is_some_and(|spec| spec.backend == Backend::Bwrap);
    if !resolves_bwrap {
        return thegn_core::testenv::require_or_skip(
            "bwrap standard pane backend resolution",
            false,
        );
    }
    true
}

struct Fixture {
    state: IsolatedState,
    runtime: tempfile::TempDir,
    captures: tempfile::TempDir,
    outside: tempfile::TempDir,
    repo: PathBuf,
    worktree: PathBuf,
    base_head: String,
    git_config: Vec<u8>,
    _daemon: RunningDaemon,
}

impl Fixture {
    fn new(deny_outside_write: bool) -> Self {
        Self::with_agent_script(deny_outside_write, None)
    }

    fn with_agent_script(deny_outside_write: bool, scripted_agent: Option<String>) -> Self {
        let state = IsolatedState::new();
        let runtime = tempfile::Builder::new()
            .prefix("tg-stage-worker-")
            .tempdir_in("/tmp")
            .expect("private daemon runtime directory");
        let captures = tempfile::tempdir_in(state.root()).expect("private capture directory");
        let outside = tempfile::tempdir().expect("private outside directory");
        assert!(
            !outside.path().starts_with(state.root()),
            "outside fixture must remain a sibling of the isolated state root"
        );
        let repo = state.root().join("repo");
        fs::create_dir(&repo).expect("create disposable repository");

        let init = Self::git(&state, &repo, ["init", "--quiet"]);
        assert_git_success(&init, "git init");
        fs::write(repo.join("README"), b"base\n").expect("write base file");
        let initial = Self::git(
            &state,
            &repo,
            [
                "-c",
                "user.name=stage-worker-e2e",
                "-c",
                "user.email=stage-worker-e2e@example.invalid",
                "add",
                "README",
            ],
        );
        assert_git_success(&initial, "git add base file");
        let initial = Self::git(
            &state,
            &repo,
            [
                "-c",
                "user.name=stage-worker-e2e",
                "-c",
                "user.email=stage-worker-e2e@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "base",
            ],
        );
        assert_git_success(&initial, "git commit base file");
        let base_head = Self::git_output(&state, &repo, ["rev-parse", "HEAD"]);
        let outside_write = if deny_outside_write {
            " && : > \"$OUTSIDE/denied\""
        } else {
            ""
        };
        let script = scripted_agent
            .map(|script| {
                let state_dir = state.state_home().join("thegn");
                let state_dir = thegn_core::util::sh_quote(&state_dir.to_string_lossy());
                script.replace("__STATE_DIR__", &state_dir)
            })
            .unwrap_or_else(|| {
                format!(
                    "printf '%s\\n' committed > stage-worker-marker && git add stage-worker-marker && git -c user.name=stage-worker-e2e -c user.email=stage-worker-e2e@example.invalid -c commit.gpgsign=false commit -m x{outside_write}"
                )
            });
        let command = format!("sh -c {}", thegn_core::util::sh_quote(&script));
        let outside_path = outside.path().to_string_lossy();
        let worktrees_dir = state.root().join("worktrees");
        let config = format!(
            "worktrees_dir = {worktrees_dir:?}\n\n[sandbox]\nenabled = true\nbackend = \"bwrap\"\nbackend_chain = [\"bwrap\"]\nprofile = \"standard\"\nnetwork = \"none\"\nenv_passthrough = []\n\n# The fixture's sentinel session bus cannot host a systemd scope, so the CPU cap is disabled for this hermetic test.\n[sandbox.limits]\ncpu_total = \"off\"\n\n[env.pipeline]\nplacement = \"local\"\n\n[env.saved]\nplacement = \"local\"\n\n[[agents]]\nname = \"stub\"\ncommand = {command:?}\n\n[[pipeline.stages]]\nname = \"commit\"\nagent = \"stub\"\nprompt = \"commit the fixture\"\nconcurrency = 1\ntimeout_secs = 60\nenv = {{ OUTSIDE = {outside_path:?}, GIT_CONFIG_GLOBAL = \"/dev/null\", GIT_CONFIG_NOSYSTEM = \"1\", GIT_TERMINAL_PROMPT = \"0\" }}\n",
        );
        let config_dir = state.config_home().join("thegn");
        fs::create_dir_all(&config_dir).expect("create isolated config directory");
        fs::write(config_dir.join("config.toml"), config).expect("write isolated config");

        let repo_arg = repo.to_str().expect("repository path is UTF-8");
        let mut create = Command::new(env!("CARGO_BIN_EXE_thegn"));
        create
            .args([
                "wt",
                "new",
                "--repo",
                repo_arg,
                "--base",
                "HEAD",
                "--env",
                "pipeline",
                "--exact-branch",
                // A lane-namespace branch: `[sandbox.git]` only carves commit
                // paths out of the read-only common dir for `<ns>/<name>`.
                "tg/worker",
                "--json",
            ])
            .envs(state_env_all(state.root()))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("THEGN_LOG")
            .env_remove("THEGN_SANDBOX_BACKEND")
            .env_remove("THEGN_DATABASE_MIGRATION_EXECUTABLE")
            .env_remove("THEGN_DATABASE_MIGRATION_AUTHORITY");
        let created = run_bounded(
            &mut create,
            captures.path(),
            "create-worktree",
            PROCESS_TIMEOUT,
        );
        assert_git_success(&created, "thegn wt new");
        let created_json: serde_json::Value =
            serde_json::from_slice(&created.stdout).expect("thegn wt new JSON is valid");
        let worktree = PathBuf::from(
            created_json["path"]
                .as_str()
                .expect("thegn wt new JSON has a worktree path"),
        );
        assert!(
            worktree.starts_with(state.root()),
            "thegn wt new escaped the isolated state root: {}",
            worktree.display()
        );

        let mut daemon_command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        daemon_command
            .arg("daemon")
            .envs(state_env_all(state.root()))
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("DBUS_SESSION_BUS_ADDRESS", BUS_SENTINEL)
            .env_remove("THEGN_LOG")
            .env_remove("THEGN_SANDBOX_BACKEND")
            .env_remove("THEGN_DATABASE_MIGRATION_EXECUTABLE")
            .env_remove("THEGN_DATABASE_MIGRATION_AUTHORITY")
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                File::create(captures.path().join("daemon.stderr")).expect("daemon stderr capture"),
            ));
        let child = daemon_command.spawn().expect("spawn isolated pane daemon");
        let mut daemon = RunningDaemon { child };
        wait_for_socket(runtime.path(), &mut daemon);
        let git_config = fs::read(repo.join(".git/config")).expect("read git config fixture");

        Self {
            state,
            runtime,
            captures,
            outside,
            repo,
            worktree,
            base_head,
            git_config,
            _daemon: daemon,
        }
    }

    fn git<'a, I>(state: &IsolatedState, cwd: &Path, args: I) -> Captured
    where
        I: IntoIterator<Item = &'a str>,
    {
        let captures = tempfile::tempdir_in(state.root()).expect("private git capture directory");
        let mut command = thegn_core::util::git_cmd(cwd);
        command
            .args(args)
            .envs(state_env_all(state.root()))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0");
        run_bounded(&mut command, captures.path(), "git", PROCESS_TIMEOUT)
    }

    fn git_output<'a, I>(state: &IsolatedState, cwd: &Path, args: I) -> String
    where
        I: IntoIterator<Item = &'a str>,
    {
        let result = Self::git(state, cwd, args);
        assert_git_success(&result, "git rev-parse");
        String::from_utf8(result.stdout)
            .expect("git output is UTF-8")
            .trim()
            .to_string()
    }

    fn cli(&self, args: &[&str]) -> Captured {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .args(args)
            .envs(state_env_all(self.state.root()))
            .env("XDG_RUNTIME_DIR", self.runtime.path())
            .env("DBUS_SESSION_BUS_ADDRESS", BUS_SENTINEL)
            .env_remove("THEGN_LOG")
            .env_remove("THEGN_SANDBOX_BACKEND")
            .env_remove("THEGN_DATABASE_MIGRATION_EXECUTABLE")
            .env_remove("THEGN_DATABASE_MIGRATION_AUTHORITY");
        run_bounded(&mut command, self.captures.path(), "cli", PROCESS_TIMEOUT)
    }

    fn run_stage(&self) -> (Captured, Captured) {
        let worktree = self.worktree.to_str().expect("worktree path is UTF-8");
        let opened = self.cli(&[
            "session",
            "open",
            "--stage",
            "commit",
            "--agent",
            "stub",
            "--headless",
            "--prompt",
            "x",
            "--worktree",
            worktree,
            "--json",
        ]);
        assert!(
            opened.status.success(),
            "stage session open failed (program {}): stdout: {} stderr: {}",
            opened.program,
            String::from_utf8_lossy(&opened.stdout),
            String::from_utf8_lossy(&opened.stderr)
        );
        let info: serde_json::Value =
            serde_json::from_slice(&opened.stdout).unwrap_or_else(|error| {
                panic!(
                    "stage session open did not emit JSON: {error}; stdout: {}; stderr: {}",
                    String::from_utf8_lossy(&opened.stdout),
                    String::from_utf8_lossy(&opened.stderr)
                )
            });
        let session = info["id"].as_str().expect("session open JSON has an id");
        let waited = self.cli(&[
            "session",
            "wait",
            "--session",
            session,
            "--until",
            "exited",
            "--timeout",
            "10000",
            "--json",
        ]);
        assert!(
            waited.status.success(),
            "session wait failed (program {}): stdout: {} stderr: {}",
            waited.program,
            String::from_utf8_lossy(&waited.stdout),
            String::from_utf8_lossy(&waited.stderr)
        );
        // Libtest shows stderr only for a failing test, so the worker pane's
        // captured output and the daemon's stderr make a failure diagnosable.
        let snapshot = self.cli(&["session", "snapshot", "--session", session, "--text"]);
        let mut diag = std::io::stderr().lock();
        let _write_result = writeln!(
            diag,
            "worker session {session}\nwait: {}\nsnapshot (status {}): {}{}\ndaemon stderr: {}",
            String::from_utf8_lossy(&waited.stdout),
            snapshot.status,
            String::from_utf8_lossy(&snapshot.stdout),
            String::from_utf8_lossy(&snapshot.stderr),
            fs::read_to_string(self.captures.path().join("daemon.stderr")).unwrap_or_default()
        );
        (opened, waited)
    }
}

fn assert_git_success(result: &Captured, operation: &str) {
    assert!(
        result.status.success(),
        "{operation} failed (program {}): stdout: {} stderr: {}",
        result.program,
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn wait_for_socket(runtime: &Path, daemon: &mut RunningDaemon) {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        if find_socket(runtime).is_some() {
            return;
        }
        if let Some(status) = daemon.child.try_wait().expect("poll isolated daemon") {
            panic!("isolated daemon exited before creating its socket ({status})");
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not create its socket within {PROCESS_TIMEOUT:?}"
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

fn tree_snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, current: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(current).expect("read state directory") {
            let path = entry.expect("read state entry").path();
            if path.is_dir() {
                files.insert(
                    path.strip_prefix(root)
                        .expect("state path is below root")
                        .to_path_buf(),
                    Vec::new(),
                );
                visit(root, &path, files);
            } else {
                let is_shm = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with("-shm"));
                let contents = if is_shm {
                    // SQLite uses shared-memory lock bytes while opening its
                    // existing WAL index read-only. The file itself must not
                    // appear or grow, but transient reader locks are expected.
                    fs::metadata(&path)
                        .expect("read shared-memory sidecar metadata")
                        .len()
                        .to_le_bytes()
                        .to_vec()
                } else {
                    fs::read(&path).expect("read state file")
                };
                files.insert(
                    path.strip_prefix(root)
                        .expect("state path is below root")
                        .to_path_buf(),
                    contents,
                );
            }
        }
    }

    let mut files = BTreeMap::new();
    if root.exists() {
        visit(root, root, &mut files);
    }
    files
}

fn run_read_only_bwrap(
    bwrap: &Path,
    capture_dir: &Path,
    label: &str,
    state_root: &Path,
    cwd: &Path,
    args: &[&str],
) -> Captured {
    let mut command = Command::new(bwrap);
    command
        .args(["--unshare-user", "--die-with-parent", "--ro-bind", "/", "/"])
        .arg("--ro-bind")
        .arg(state_root)
        .arg(state_root)
        .arg("--chdir")
        .arg(cwd)
        .arg("--")
        .arg(env!("CARGO_BIN_EXE_thegn"))
        .args(args)
        .envs(state_env_all(state_root))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("THEGN_CHANNEL", "stable")
        .env("THEGN_SANDBOX", "1")
        .env_remove("THEGN_LOG")
        .env_remove("THEGN_DATABASE_MIGRATION_EXECUTABLE")
        .env_remove("THEGN_DATABASE_MIGRATION_AUTHORITY");
    run_bounded(&mut command, capture_dir, label, PROCESS_TIMEOUT)
}

fn run_host_read_only_bwrap(
    bwrap: &Path,
    capture_dir: &Path,
    label: &str,
    state_root: &Path,
    cwd: &Path,
    args: &[&str],
) -> Captured {
    let mut command = Command::new(bwrap);
    command
        .args(["--unshare-user", "--die-with-parent", "--ro-bind", "/", "/"])
        .arg("--ro-bind")
        .arg(state_root)
        .arg(state_root)
        .arg("--chdir")
        .arg(cwd)
        .arg("--")
        .arg(env!("CARGO_BIN_EXE_thegn"))
        .args(args)
        .envs(state_env_all(state_root))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("THEGN_CHANNEL", "stable")
        .env_remove("THEGN_SANDBOX")
        .env_remove("THEGN_LOG")
        .env_remove("THEGN_DATABASE_MIGRATION_EXECUTABLE")
        .env_remove("THEGN_DATABASE_MIGRATION_AUTHORITY");
    run_bounded(&mut command, capture_dir, label, PROCESS_TIMEOUT)
}

fn run_read_only_bwrap_with_stdin(
    bwrap: &Path,
    capture_dir: &Path,
    label: &str,
    state_root: &Path,
    runtime_and_cwd: (&Path, &Path),
    args: &[&str],
    input: &str,
) -> Captured {
    let (runtime_dir, cwd) = runtime_and_cwd;
    let mut command = Command::new(bwrap);
    command
        .args(["--unshare-user", "--die-with-parent", "--ro-bind", "/", "/"])
        .arg("--ro-bind")
        .arg(state_root)
        .arg(state_root)
        .arg("--chdir")
        .arg(cwd)
        .arg("--")
        .arg(env!("CARGO_BIN_EXE_thegn"))
        .args(args)
        .envs(state_env_all(state_root))
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("THEGN_CHANNEL", "stable")
        .env_remove("THEGN_LOG")
        .env_remove("THEGN_DATABASE_MIGRATION_EXECUTABLE")
        .env_remove("THEGN_DATABASE_MIGRATION_AUTHORITY")
        .env_remove("THEGN_CONTROL_ADDR")
        .env_remove("THEGN_CONTROL_TOKEN")
        .stdin(Stdio::piped());
    let stdout = capture_dir.join(format!("{label}.stdout"));
    let stderr = capture_dir.join(format!("{label}.stderr"));
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = spawn_captured(&mut command, &stdout, &stderr);
    child
        .stdin
        .take()
        .expect("MCP child stdin")
        .write_all(input.as_bytes())
        .expect("write MCP request stream");
    wait_bounded(child, program, &stdout, &stderr, PROCESS_TIMEOUT)
}

fn assert_read_only_mcp_exchange(
    responses: &[serde_json::Value],
    worktree_text: &str,
    expected_source: &str,
) {
    let response = |id| {
        responses
            .iter()
            .find(|value| value["id"] == id)
            .unwrap_or_else(|| panic!("missing MCP response {id}: {responses:?}"))
    };
    assert!(response(1)["result"]["protocolVersion"].is_string());
    let listed = response(2)["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list failed: {}", response(2)));
    assert!(
        listed.iter().any(|tool| tool["name"] == "worktrees_list"),
        "read scope omitted worktrees_list"
    );
    assert!(
        listed.iter().any(|tool| tool["name"] == "semantic.map"),
        "read scope omitted semantic.map"
    );
    assert!(
        listed
            .iter()
            .any(|tool| tool["name"] == "semantic.blast_radius"),
        "read scope omitted semantic.blast_radius"
    );
    assert!(
        !listed.iter().any(|tool| tool["name"] == "sessions_kill"),
        "read scope listed a write tool"
    );
    let inventory: serde_json::Value = serde_json::from_str(
        response(3)["result"]["content"][0]["text"]
            .as_str()
            .expect("worktree inventory is text"),
    )
    .expect("worktree inventory JSON");
    assert_eq!(inventory["source"], expected_source);
    assert!(
        inventory["worktrees"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["path"] == worktree_text)),
        "MCP omitted the seeded worktree: {inventory}"
    );
    assert_eq!(response(4)["error"]["code"], -32001);
    assert!(
        response(4)["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("scope `write`"))
    );
}

fn mcp_tool_payload(responses: &[serde_json::Value], id: u64) -> serde_json::Value {
    let response = responses
        .iter()
        .find(|value| value["id"] == id)
        .unwrap_or_else(|| panic!("missing MCP response {id}: {responses:?}"));
    serde_json::from_str(
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("MCP tool {id} returned no text: {response}")),
    )
    .unwrap_or_else(|error| panic!("MCP tool {id} returned invalid JSON: {error}"))
}

fn assert_read_only_semantic_exchange(responses: &[serde_json::Value]) {
    let warm_map = mcp_tool_payload(responses, 5);
    assert_eq!(warm_map["shown"], 2);
    assert_eq!(warm_map["rows"][0]["name"], "callee");
    assert_eq!(warm_map["rows"][0]["degree"], 1);
    assert_eq!(warm_map["has_indexable_files"], true);

    let warm_blast = mcp_tool_payload(responses, 6);
    assert_eq!(warm_blast["available"], true);
    assert!(warm_blast["changed"].as_array().is_some_and(|changed| {
        changed.iter().any(|entity| {
            entity["name"] == "callee"
                && entity["callers"].as_array().is_some_and(|callers| {
                    callers
                        .iter()
                        .any(|caller| caller["name"] == "expected_caller")
                })
        })
    }));

    let cold_map = mcp_tool_payload(responses, 7);
    assert_eq!(cold_map["partial"], true, "cold fixture exceeds file cap 2");
    assert_eq!(
        cold_map["total"], 2,
        "cold crawl indexes only the configured cap"
    );
    assert_eq!(cold_map["shown"], 1, "configured map budget is 3 lines");
    assert_eq!(cold_map["rows"][0]["name"], "cold_alpha");
    assert_eq!(cold_map["rows"][0]["file"], "a.rs");

    let cold_blast = mcp_tool_payload(responses, 8);
    assert_eq!(cold_blast["available"], false);
    assert!(
        cold_blast["message"]
            .as_str()
            .is_some_and(|message| message.contains("graph unavailable"))
    );
}

fn wait_exit_code(waited: &Captured) -> i64 {
    let outcome: serde_json::Value =
        serde_json::from_slice(&waited.stdout).unwrap_or_else(|error| {
            panic!(
                "session wait did not emit JSON: {error}; stdout: {}; stderr: {}",
                String::from_utf8_lossy(&waited.stdout),
                String::from_utf8_lossy(&waited.stderr)
            )
        });
    outcome["exit_code"]
        .as_i64()
        .expect("session wait JSON has an exit code")
}

#[test]
fn stage_worker_commit_e2e_commits_in_the_isolated_worktree() {
    if !required_prerequisites() {
        return;
    }
    let fixture = Fixture::new(false);
    let (_opened, waited) = fixture.run_stage();
    assert_eq!(wait_exit_code(&waited), 0, "worker commit must succeed");
    let head = Fixture::git_output(&fixture.state, &fixture.worktree, ["rev-parse", "HEAD"]);
    assert_ne!(head, fixture.base_head, "worker commit advanced HEAD");
    assert!(
        fixture.worktree.join("stage-worker-marker").is_file(),
        "worker commit left its staged file in the worktree"
    );
}

#[test]
fn stage_worker_commit_e2e_denies_writes_outside_the_mounted_worktree() {
    if !required_prerequisites() {
        return;
    }
    let fixture = Fixture::new(true);
    let (_opened, waited) = fixture.run_stage();
    assert_ne!(
        wait_exit_code(&waited),
        0,
        "worker must fail when its script writes to the unmounted sibling"
    );
    assert!(
        !fixture.outside.path().join("denied").exists(),
        "worker wrote through the sandbox boundary: {}",
        fixture.outside.path().join("denied").display()
    );
    let head = Fixture::git_output(&fixture.state, &fixture.worktree, ["rev-parse", "HEAD"]);
    assert_ne!(
        head, fixture.base_head,
        "the commit completed before denial"
    );
    let config = fixture.repo.join(".git/config");
    assert_eq!(
        fs::read(&config).expect("read git config after worker"),
        fixture.git_config,
        "git config stayed unchanged (and therefore read-only when the launch pins it)"
    );
}

#[test]
fn read_only_state_commands_work_in_pipeline_sandbox_without_mutation() {
    if !required_prerequisites() {
        return;
    }
    use thegn_core::semantic::EntityKind;
    use thegn_core::semantic_graph::entity_id_at;
    use thegn_core::store::{SemEdgeRow, SemEntityRow, SemanticStore, WorkspaceStore};

    let state = IsolatedState::new();
    let captures = tempfile::tempdir().expect("private command captures");
    let runtime = tempfile::Builder::new()
        .prefix("tg-readonly-mcp-")
        .tempdir_in("/tmp")
        .expect("private MCP daemon runtime");
    let repo = state.root().join("repo");
    let worktree = state.root().join("worktrees").join("tg-demo");
    fs::create_dir_all(&repo).expect("create fixture repository");
    let init = run_bounded(
        thegn_core::util::git_cmd(&repo).args(["init", "--quiet", "--initial-branch=main"]),
        captures.path(),
        "readonly-git-init",
        PROCESS_TIMEOUT,
    );
    assert_git_success(&init, "git init");
    fs::write(repo.join("README"), b"fixture\n").expect("write fixture file");
    fs::write(
        repo.join("lib.rs"),
        "pub fn callee() -> u8 { 1 }\npub fn expected_caller() -> u8 { callee() }\n",
    )
    .expect("write semantic fixture");
    let add = run_bounded(
        thegn_core::util::git_cmd(&repo).args(["add", "README", "lib.rs"]),
        captures.path(),
        "readonly-git-add",
        PROCESS_TIMEOUT,
    );
    assert_git_success(&add, "git add");
    let commit = run_bounded(
        thegn_core::util::git_cmd(&repo).args([
            "-c",
            "user.name=stage-worker-e2e",
            "-c",
            "user.email=stage-worker-e2e@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "fixture",
        ]),
        captures.path(),
        "readonly-git-commit",
        PROCESS_TIMEOUT,
    );
    assert_git_success(&commit, "git commit");
    fs::create_dir_all(worktree.parent().expect("worktree parent"))
        .expect("create worktree parent");
    let repo_text = repo.to_str().expect("repo path is UTF-8");
    let worktree_text = worktree.to_str().expect("worktree path is UTF-8");
    let worktree_add = run_bounded(
        thegn_core::util::git_cmd(&repo).args([
            "worktree",
            "add",
            "--quiet",
            "-b",
            "tg/demo",
            worktree_text,
        ]),
        captures.path(),
        "readonly-git-worktree-add",
        PROCESS_TIMEOUT,
    );
    assert_git_success(&worktree_add, "git worktree add");
    fs::write(
        worktree.join("lib.rs"),
        "pub fn callee() -> u8 { 2 }\npub fn expected_caller() -> u8 { callee() }\n",
    )
    .expect("edit semantic callee");

    let cold_repo = captures.path().join("cold-semantic-repo");
    fs::create_dir_all(&cold_repo).expect("create cold semantic repository");
    let cold_init = run_bounded(
        thegn_core::util::git_cmd(&cold_repo).args(["init", "--quiet", "--initial-branch=main"]),
        captures.path(),
        "readonly-semantic-cold-init",
        PROCESS_TIMEOUT,
    );
    assert_git_success(&cold_init, "cold semantic git init");
    for (name, source) in [
        ("a.rs", "pub fn cold_alpha() {}\n"),
        ("b.rs", "pub fn cold_beta() {}\n"),
        ("c.rs", "pub fn cold_gamma() {}\n"),
    ] {
        fs::write(cold_repo.join(name), source).expect("write cold semantic source");
    }
    let cold_add = run_bounded(
        thegn_core::util::git_cmd(&cold_repo).args(["add", "a.rs", "b.rs", "c.rs"]),
        captures.path(),
        "readonly-semantic-cold-add",
        PROCESS_TIMEOUT,
    );
    assert_git_success(&cold_add, "cold semantic git add");
    let cold_commit = run_bounded(
        thegn_core::util::git_cmd(&cold_repo).args([
            "-c",
            "user.name=stage-worker-e2e",
            "-c",
            "user.email=stage-worker-e2e@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "cold semantic fixture",
        ]),
        captures.path(),
        "readonly-semantic-cold-commit",
        PROCESS_TIMEOUT,
    );
    assert_git_success(&cold_commit, "cold semantic git commit");

    let config_dir = state.config_home().join("thegn");
    fs::create_dir_all(&config_dir).expect("create isolated config directory");
    fs::write(
        config_dir.join("config.toml"),
        format!(
            "worktrees_dir = {:?}\nbranch_prefix = \"tg/\"\n\n[env.saved]\nplacement = \"local\"\n\n[semantic]\nindex_max_files = 2\nmap_budget_lines = 3\n",
            state.root().join("worktrees")
        ),
    )
    .expect("write isolated config");

    let db = thegn_core::db::Db::open().expect("open isolated state DB");
    db.put_workspace(repo_text, "fixture-repo", "repo")
        .expect("seed workspace");
    db.put_worktree(
        "fixture-repo/demo",
        repo_text,
        worktree_text,
        "tg/demo",
        None,
        None,
    )
    .expect("seed worktree");
    db.set_worktree_env(worktree_text, "saved")
        .expect("seed saved environment selection");
    let session_store = state.root().join(".claude/projects/fixture");
    fs::create_dir_all(&session_store).expect("create Claude session store");
    fs::write(
        session_store.join("session-the-3644.jsonl"),
        format!("{{\"cwd\":{worktree_text:?}}}\n"),
    )
    .expect("write session fixture");
    let semantic_file = worktree.join("lib.rs").to_string_lossy().into_owned();
    let callee_id = entity_id_at(
        worktree_text,
        &semantic_file,
        "callee",
        EntityKind::Function,
        1,
    );
    let caller_id = entity_id_at(
        worktree_text,
        &semantic_file,
        "expected_caller",
        EntityKind::Function,
        2,
    );
    db.replace_file_entities(
        &semantic_file,
        &[
            SemEntityRow {
                id: callee_id.clone(),
                file: semantic_file.clone(),
                name: "callee".to_string(),
                kind: EntityKind::Function,
                start_line: 1,
                end_line: 1,
                source_hash: "seeded-warm-index".to_string(),
            },
            SemEntityRow {
                id: caller_id.clone(),
                file: semantic_file.clone(),
                name: "expected_caller".to_string(),
                kind: EntityKind::Function,
                start_line: 2,
                end_line: 2,
                source_hash: "seeded-warm-index".to_string(),
            },
        ],
    )
    .expect("seed semantic entities");
    db.replace_edges_for_dsts(
        std::slice::from_ref(&callee_id),
        &[SemEdgeRow {
            src_id: caller_id,
            dst_id: callee_id.clone(),
            kind: "call".to_string(),
        }],
    )
    .expect("seed semantic caller edge");
    let db_path = state.state_home().join("thegn/thegn.db");
    assert!(
        fs::metadata(db_path.with_file_name("thegn.db-wal"))
            .expect("current WAL exists for live DB")
            .len()
            > 0,
        "fixture keeps the saved selection in the current WAL"
    );

    let bwrap = std::env::split_paths(&std::env::var_os("PATH").expect("PATH is set"))
        .map(|dir| dir.join("bwrap"))
        .find(|candidate| candidate.is_file())
        .expect("prerequisite check found bwrap");
    let state_dir = state.state_home();
    let wal_root = tempfile::tempdir().expect("private residual-WAL state root");
    let wal_db_path = wal_root.path().join("state/thegn/thegn.db");
    fs::create_dir_all(wal_db_path.parent().expect("residual-WAL DB parent"))
        .expect("create residual-WAL DB parent");
    let wal_db = thegn_core::db::Db::open_at(&wal_db_path).expect("create residual-WAL DB");
    wal_db
        .set_worktree_env("/repo/residual-wal", "saved")
        .expect("write residual-WAL fixture row");
    let wal_path = wal_db_path.with_file_name("thegn.db-wal");
    assert!(
        fs::metadata(&wal_path)
            .expect("residual WAL exists while its connection is open")
            .len()
            > 0
    );
    fs::remove_file(wal_db_path.with_file_name("thegn.db-shm"))
        .expect("remove residual-WAL shared-memory index");
    let wal_failure = run_read_only_bwrap(
        &bwrap,
        captures.path(),
        "readonly-wal-without-index",
        wal_root.path(),
        &repo,
        &["info", "--json"],
    );
    let wal_stderr = String::from_utf8_lossy(&wal_failure.stderr);
    assert!(
        !wal_failure.status.success(),
        "WAL without index was accepted"
    );
    assert!(
        wal_stderr.contains("sandbox restriction")
            && wal_stderr.contains("sandbox cannot recover it")
            && wal_stderr.contains("allowed host or daemon path"),
        "missing residual-WAL recovery guidance: {wal_stderr}"
    );
    assert!(!wal_stderr.contains(wal_db_path.to_string_lossy().as_ref()));

    let host_readonly_failure = run_host_read_only_bwrap(
        &bwrap,
        captures.path(),
        "host-readonly-wal-without-index",
        wal_root.path(),
        &repo,
        &["info", "--json"],
    );
    let host_readonly_stderr = String::from_utf8_lossy(&host_readonly_failure.stderr);
    assert!(
        !host_readonly_failure.status.success(),
        "host-side read-only WAL without index was accepted"
    );
    assert!(
        host_readonly_stderr.contains("check host state directory access")
            && !host_readonly_stderr.contains("sandbox cannot recover it")
            && !host_readonly_stderr.contains(wal_db_path.to_string_lossy().as_ref()),
        "host-side failure received the wrong diagnostic: {host_readonly_stderr}"
    );

    let mcp_input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"fixture\",\"version\":\"1\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"semantic.map\",\"arguments\":{\"worktree\":\"/repo/residual-wal\"}}}\n"
    );
    let mcp_wal_failure = run_read_only_bwrap_with_stdin(
        &bwrap,
        captures.path(),
        "readonly-mcp-wal-without-index",
        wal_root.path(),
        (runtime.path(), &repo),
        &["mcp", "serve", "--scopes", "read"],
        mcp_input,
    );
    assert!(
        mcp_wal_failure.status.success(),
        "read-scope MCP process failed: {}",
        String::from_utf8_lossy(&mcp_wal_failure.stderr)
    );
    let responses = String::from_utf8_lossy(&mcp_wal_failure.stdout)
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("MCP response JSON"))
        .collect::<Vec<_>>();
    let response = responses
        .iter()
        .find(|response| response["id"] == 2)
        .expect("semantic.map response");
    assert_eq!(response["jsonrpc"], "2.0");
    assert!(
        response["error"]["message"]
            .as_str()
            .is_some_and(|message| {
                message.contains("sandbox cannot recover it")
                    && message.contains("allowed host or daemon path")
                    && !message.contains(wal_db_path.to_string_lossy().as_ref())
            }),
        "missing safe MCP WAL diagnostic: {response}"
    );
    drop(wal_db);
    let before = tree_snapshot(&state_dir);
    for (label, args) in [
        (
            "readonly-info",
            vec!["info", "--worktree", worktree_text, "--json"],
        ),
        (
            "readonly-env",
            vec!["env", "show", "--worktree", worktree_text],
        ),
        ("readonly-list", vec!["wt", "list", "--json"]),
        ("readonly-help", vec!["--help"]),
    ] {
        let result =
            run_read_only_bwrap(&bwrap, captures.path(), label, state.root(), &repo, &args);
        assert!(
            result.status.success(),
            "{label} failed: stdout: {} stderr: {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        let output = String::from_utf8_lossy(&result.stdout);
        if label == "readonly-info" {
            assert!(
                output.contains(worktree_text),
                "info omitted the seeded worktree"
            );
            assert!(
                output.contains("saved"),
                "info omitted the saved environment"
            );
        } else if label == "readonly-env" {
            assert!(
                output.contains("env:      saved"),
                "env show omitted the saved selection"
            );
            assert!(
                output.contains("location:  local"),
                "env show omitted the seeded location"
            );
        } else if label == "readonly-list" {
            assert!(
                output.contains("tg/demo"),
                "wt list omitted the seeded worktree"
            );
        } else {
            assert!(
                output.contains("Usage: thegn"),
                "help did not render CLI usage"
            );
        }
    }
    let mcp_requests = [
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                       "clientInfo": {"name": "readonly-fixture", "version": "1"}}
        }),
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "worktrees_list", "arguments": {}}
        }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "sessions_kill", "arguments": {"session": "fixture"}}
        }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {"name": "semantic.map", "arguments": {
                "worktree": worktree_text, "file": "lib.rs"
            }}
        }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {"name": "semantic.blast_radius", "arguments": {
                "worktree": worktree_text
            }}
        }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": "semantic.map", "arguments": {
                "worktree": cold_repo.to_string_lossy()
            }}
        }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 8, "method": "tools/call",
            "params": {"name": "semantic.blast_radius", "arguments": {
                "worktree": cold_repo.to_string_lossy()
            }}
        }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": "agent_sessions", "arguments": {}}
        }),
    ];
    let mcp_input = mcp_requests
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let mcp = run_read_only_bwrap_with_stdin(
        &bwrap,
        captures.path(),
        "readonly-mcp",
        state.root(),
        (runtime.path(), &repo),
        &["mcp", "serve", "--scopes", "read"],
        &format!("{mcp_input}\n"),
    );
    assert!(
        mcp.status.success(),
        "read-scope MCP failed: stdout: {} stderr: {}",
        String::from_utf8_lossy(&mcp.stdout),
        String::from_utf8_lossy(&mcp.stderr)
    );
    let responses = String::from_utf8(mcp.stdout)
        .expect("MCP stdout is UTF-8")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("MCP response JSON"))
        .collect::<Vec<_>>();
    assert_read_only_mcp_exchange(&responses, worktree_text, "db-cache");
    assert_read_only_semantic_exchange(&responses);
    let sessions_payload = mcp_tool_payload(&responses, 9);
    let sessions = sessions_payload["sessions"]
        .as_array()
        .expect("agent.sessions returns a session array");
    let session = sessions
        .iter()
        .find(|session| session["id"] == "session-the-3644")
        .expect("agent.sessions returns the fixture session");
    assert_eq!(session["worktree"], worktree_text);
    assert_eq!(session["unlinked"], false);
    assert_eq!(
        tree_snapshot(&state_dir),
        before,
        "read commands changed state"
    );
    assert!(
        !tree_snapshot(&state_dir)
            .keys()
            .any(|path| path.to_string_lossy().ends_with(".schema.lock")),
        "read-only MCP created a schema-lock file"
    );
    let daemon_runtime = runtime.path().join("daemon");
    let client_runtime = runtime.path().join("client");
    fs::create_dir_all(&daemon_runtime).expect("create daemon runtime");
    fs::create_dir_all(&client_runtime).expect("create client runtime");
    let mut daemon_command = Command::new(env!("CARGO_BIN_EXE_thegn"));
    daemon_command
        .arg("daemon")
        .envs(state_env_all(state.root()))
        .env("XDG_RUNTIME_DIR", &daemon_runtime)
        .env("DBUS_SESSION_BUS_ADDRESS", BUS_SENTINEL)
        .env_remove("THEGN_LOG")
        .env_remove("THEGN_DATABASE_MIGRATION_EXECUTABLE")
        .env_remove("THEGN_DATABASE_MIGRATION_AUTHORITY")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = daemon_command.spawn().expect("start fixture daemon");
    let mut daemon = RunningDaemon { child };
    wait_for_socket(&daemon_runtime, &mut daemon);
    let mcp_with_daemon = run_read_only_bwrap_with_stdin(
        &bwrap,
        captures.path(),
        "readonly-mcp-daemon",
        state.root(),
        (&client_runtime, &repo),
        &["mcp", "serve", "--scopes", "read"],
        &format!("{mcp_input}\n"),
    );
    assert!(
        mcp_with_daemon.status.success(),
        "read-scope MCP with daemon failed: stdout: {} stderr: {}",
        String::from_utf8_lossy(&mcp_with_daemon.stdout),
        String::from_utf8_lossy(&mcp_with_daemon.stderr)
    );
    let daemon_responses = String::from_utf8(mcp_with_daemon.stdout)
        .expect("MCP stdout is UTF-8")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("MCP response JSON"))
        .collect::<Vec<_>>();
    assert_read_only_mcp_exchange(&daemon_responses, worktree_text, "daemon");
    assert_read_only_semantic_exchange(&daemon_responses);
    drop(daemon);
    drop(db);

    let profile_root = state.thegn_dir().join("profiles").join("readonly-profile");
    fs::create_dir_all(profile_root.parent().expect("profiles parent"))
        .expect("create profile parent");
    thegn_core::fsperm::restrict_dir_to_owner(profile_root.parent().expect("profiles parent"))
        .expect("set profiles parent mode");
    fs::create_dir_all(&profile_root).expect("create initialized profile root");
    thegn_core::fsperm::restrict_dir_to_owner(&profile_root)
        .expect("set initialized profile root mode");
    for relative in ["state/thegn", "config/git", "config/gh", "gnupg"] {
        let path = profile_root.join(relative);
        fs::create_dir_all(&path).expect("create initialized profile directory");
        thegn_core::fsperm::restrict_dir_to_owner(&path)
            .expect("set initialized profile directory mode");
    }
    let profile_db_path = profile_root.join("state/thegn/thegn.db");
    drop(thegn_core::db::Db::open_at(&profile_db_path).expect("initialize profile DB"));
    let profile_before = tree_snapshot(state.root());
    let profile = run_read_only_bwrap(
        &bwrap,
        captures.path(),
        "readonly-initialized-profile-env",
        state.root(),
        &repo,
        &["--profile", "readonly-profile", "env", "show"],
    );
    assert!(
        profile.status.success(),
        "read-only profile startup failed: {}",
        String::from_utf8_lossy(&profile.stderr)
    );
    assert_eq!(
        tree_snapshot(state.root()),
        profile_before,
        "read-only profile startup changed initialized state"
    );

    let stable = tempfile::tempdir().expect("private stable-channel state");
    let stable_captures = tempfile::tempdir().expect("private stable-channel captures");
    let stable_config = stable.path().join(".config/thegn/config.toml");
    fs::create_dir_all(stable_config.parent().expect("stable config parent"))
        .expect("create stable config parent");
    fs::write(&stable_config, "[env.saved]\nplacement = \"k8s\"\n")
        .expect("write experimental environment config");
    let stable_db = stable.path().join("state/thegn/thegn.db");
    fs::create_dir_all(stable_db.parent().expect("stable database parent"))
        .expect("create stable database parent");
    let db = thegn_core::db::Db::open_at(&stable_db).expect("initialize stable state DB");
    db.set_worktree_env(repo.to_str().expect("repo path is UTF-8"), "saved")
        .expect("seed saved experimental selection");
    drop(db);
    let stable_before = tree_snapshot(stable.path());
    let stable_report = run_read_only_bwrap(
        &bwrap,
        stable_captures.path(),
        "readonly-stable-channel-env",
        stable.path(),
        &repo,
        &["env", "show"],
    );
    assert!(
        stable_report.status.success(),
        "stable-channel env report failed: {}",
        String::from_utf8_lossy(&stable_report.stderr)
    );
    let stable_output = String::from_utf8_lossy(&stable_report.stdout);
    assert!(
        stable_output.contains("placement: local"),
        "stable report did not clamp the saved Kubernetes env: {stable_output}"
    );
    assert_eq!(
        tree_snapshot(stable.path()),
        stable_before,
        "stable-channel read changed state"
    );

    let absent = tempfile::tempdir().expect("private absent-state root");
    let absent_captures = tempfile::tempdir().expect("private absent-state captures");
    let absent_before = tree_snapshot(absent.path());
    for (label, args) in [
        ("absent-info", vec!["info", "--json"]),
        ("absent-env", vec!["env", "show"]),
        ("absent-list", vec!["wt", "list", "--json"]),
        ("absent-help", vec!["--help"]),
    ] {
        let result = run_read_only_bwrap(
            &bwrap,
            absent_captures.path(),
            label,
            absent.path(),
            &repo,
            &args,
        );
        let output = String::from_utf8_lossy(&result.stdout);
        match label {
            "absent-info" => {
                assert!(!result.status.success(), "info needs a workspace target");
                assert!(
                    String::from_utf8_lossy(&result.stderr)
                        .contains("not inside a thegn workspace"),
                    "first-run info should report its missing workspace"
                );
            }
            "absent-env" => {
                assert!(result.status.success(), "env show failed: {output}");
                assert!(
                    output.contains("placement: local"),
                    "env show lost its first-run local default"
                );
            }
            "absent-list" => {
                assert!(result.status.success(), "wt list failed: {output}");
                assert!(
                    !output.contains("tg/demo"),
                    "empty store listed an unseeded worktree"
                );
            }
            _ => {
                assert!(result.status.success(), "help failed: {output}");
                assert!(
                    output.contains("Usage: thegn"),
                    "help did not render CLI usage"
                );
            }
        }
    }
    assert!(
        !absent.path().join("state/thegn/thegn.db").exists(),
        "absent-state read created a database"
    );
    assert_eq!(
        tree_snapshot(absent.path()),
        absent_before,
        "first-run commands changed state"
    );

    let checked_db = absent.path().join("state/thegn/thegn.db");
    fs::create_dir_all(checked_db.parent().expect("checked database parent"))
        .expect("create checked database parent");
    drop(thegn_core::db::Db::open_at(&checked_db).expect("create checked lookup database"));
    let conn = rusqlite::Connection::open(&checked_db).expect("open checked lookup fixture");
    conn.execute_batch("DROP TABLE worktrees;")
        .expect("make checked location lookup fail");
    drop(conn);
    let location_failure = run_read_only_bwrap(
        &bwrap,
        absent_captures.path(),
        "readonly-location-failure-env",
        absent.path(),
        &repo,
        &["env", "show"],
    );
    assert!(
        !location_failure.status.success(),
        "failed location read fell back to local"
    );
    let location_error = String::from_utf8_lossy(&location_failure.stderr);
    assert!(
        location_error.contains("env show refused"),
        "missing refusal: {location_error}"
    );
    assert!(!String::from_utf8_lossy(&location_failure.stdout).contains("placement: local"));

    let corrupt_db = absent.path().join("state/thegn/thegn.db");
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = corrupt_db.with_file_name(format!("thegn.db{suffix}"));
        if sidecar.exists() {
            fs::remove_file(sidecar).expect("remove checked lookup sidecar");
        }
    }
    fs::remove_file(&corrupt_db).expect("remove checked lookup database");
    fs::create_dir_all(corrupt_db.parent().expect("database parent"))
        .expect("create corrupt database parent");
    fs::write(&corrupt_db, b"existing but unreadable state").expect("write corrupt database");
    let corrupt_before = fs::read(&corrupt_db).expect("read corrupt database");
    let corrupt = run_read_only_bwrap(
        &bwrap,
        absent_captures.path(),
        "readonly-corrupt-env",
        absent.path(),
        &repo,
        &["env", "show"],
    );
    assert!(
        !corrupt.status.success(),
        "unreadable store fell back to local/default"
    );
    assert_eq!(
        fs::read(&corrupt_db).expect("read corrupt database after"),
        corrupt_before
    );

    let newer = tempfile::tempdir().expect("private newer-schema root");
    let newer_captures = tempfile::tempdir().expect("private newer-schema captures");
    let newer_db = newer.path().join("state/thegn/thegn.db");
    fs::create_dir_all(newer_db.parent().expect("newer database parent"))
        .expect("create newer database parent");
    drop(thegn_core::db::Db::open_at(&newer_db).expect("create newer-schema database"));
    let conn = rusqlite::Connection::open(&newer_db).expect("open newer-schema fixture");
    conn.pragma_update(None, "user_version", thegn_core::db::SCHEMA_VERSION + 1)
        .expect("stamp newer schema");
    drop(conn);
    let newer_before = tree_snapshot(newer.path());
    let refusal = run_read_only_bwrap(
        &bwrap,
        newer_captures.path(),
        "readonly-newer-schema-env",
        newer.path(),
        &repo,
        &["env", "show"],
    );
    assert!(
        !refusal.status.success(),
        "newer schema was silently reported"
    );
    assert!(
        String::from_utf8_lossy(&refusal.stderr).contains("database schema v"),
        "newer-schema refusal omitted the observed version"
    );
    assert_eq!(
        tree_snapshot(newer.path()),
        newer_before,
        "newer-schema refusal changed the state database"
    );
}

#[test]
fn pipeline_stage_worker_runs_read_only_reports_on_its_read_only_state_mount() {
    if !required_prerequisites() {
        return;
    }
    use thegn_core::store::WorkspaceStore;

    let binary = env!("CARGO_BIN_EXE_thegn");
    let binary = thegn_core::util::sh_quote(binary);
    let script = format!(
        "set -eu\ntest ! -w __STATE_DIR__\nprintf '%s\\n' read-only > state-mount.txt\n{binary} info --json > readonly-info.json\n{binary} env show > readonly-env.txt\n{binary} wt list --json > readonly-list.json\n{binary} --help > readonly-help.txt"
    );
    let fixture = Fixture::with_agent_script(false, Some(script));
    let db_path = fixture.state.state_home().join("thegn/thegn.db");
    let db = thegn_core::db::Db::open_at(&db_path).expect("open fixture state DB");
    let worktree = fixture.worktree.to_str().expect("worktree path is UTF-8");
    db.set_worktree_env(worktree, "saved")
        .expect("seed saved selection");
    let saved_location = r#"{"control_prefix":["sprite","exec"],"path":"/workspace"}"#;
    db.set_worktree_location(worktree, saved_location)
        .expect("seed distinguishable worktree location");
    drop(db);

    let (_opened, waited) = fixture.run_stage();
    assert_eq!(wait_exit_code(&waited), 0, "read-only report worker failed");
    assert_eq!(
        fs::read_to_string(fixture.worktree.join("state-mount.txt"))
            .expect("worker confirmed state mount permissions"),
        "read-only\n"
    );

    let info: serde_json::Value = serde_json::from_slice(
        &fs::read(fixture.worktree.join("readonly-info.json")).expect("read info report"),
    )
    .expect("info report JSON is valid");
    assert_eq!(info["target"]["worktree"], worktree);
    assert!(
        info.to_string().contains("saved"),
        "info omitted the saved environment selection"
    );
    let env =
        fs::read_to_string(fixture.worktree.join("readonly-env.txt")).expect("read env report");
    assert!(
        env.contains("env:      saved"),
        "env show omitted saved selection"
    );
    assert!(
        env.contains(saved_location),
        "env show omitted stored worktree location"
    );
    let list: serde_json::Value = serde_json::from_slice(
        &fs::read(fixture.worktree.join("readonly-list.json")).expect("read worktree list"),
    )
    .expect("worktree list JSON is valid");
    assert!(
        list.as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["path"] == worktree)),
        "wt list omitted the seeded worktree"
    );
    assert!(
        fs::read_to_string(fixture.worktree.join("readonly-help.txt"))
            .expect("read help output")
            .contains("Usage: thegn"),
        "help did not render usage"
    );
}

#[test]
fn env_show_reads_a_legacy_provisioned_marker_without_promoting_it() {
    use thegn_core::store::WorkspaceStore;

    let state = IsolatedState::new();
    let captures = tempfile::tempdir().expect("private env-show captures");
    let repo = state.root().join("repo");
    fs::create_dir(&repo).expect("create env-show repository");
    let config_dir = state.config_home().join("thegn");
    fs::create_dir_all(&config_dir).expect("create env-show config directory");
    let id = "thegn-tg-legacy-marker-check";
    fs::write(
        config_dir.join("config.toml"),
        format!(
            "[env.saved]\nplacement = \"provider\"\n\n[env.saved.provider]\nprovider = \"sprites\"\nid = {id:?}\n"
        ),
    )
    .expect("write provider environment config");
    let db_path = state.state_home().join("thegn/thegn.db");
    fs::create_dir_all(db_path.parent().expect("env-show DB parent"))
        .expect("create env-show DB parent");
    let db = thegn_core::db::Db::open_at(&db_path).expect("initialize env-show DB");
    let repo_text = repo.to_str().expect("repository path is UTF-8");
    db.set_worktree_env(repo_text, "saved")
        .expect("seed provider environment selection");
    drop(db);

    let legacy_marker = state.thegn_dir().join("provisioned").join(id);
    fs::create_dir_all(legacy_marker.parent().expect("legacy marker parent"))
        .expect("create legacy marker directory");
    fs::write(&legacy_marker, b"1").expect("write legacy marker");
    let promoted_marker = state
        .state_home()
        .join("thegn/provider/provisioned")
        .join(id);
    assert!(!promoted_marker.exists());

    let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
    command
        .args(["env", "show"])
        .current_dir(&repo)
        .envs(state_env_all(state.root()))
        .env("THEGN_CHANNEL", "stable")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    let result = run_bounded(
        &mut command,
        captures.path(),
        "legacy-env-show",
        PROCESS_TIMEOUT,
    );
    assert!(
        result.status.success(),
        "env show failed: stdout: {} stderr: {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("(provisioned here)"),
        "env show did not report the legacy marker"
    );
    assert!(
        !promoted_marker.exists(),
        "env show promoted the legacy marker"
    );
}
