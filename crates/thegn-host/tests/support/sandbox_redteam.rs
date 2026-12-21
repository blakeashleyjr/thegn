//! Shared real-backend fixtures for the opt-in local sandbox red-team suites.
#![allow(
    dead_code,
    reason = "the bwrap and OCI integration targets use different fixture subsets"
)]

use std::cell::RefCell;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use thegn_core::config::{Network, SandboxBackend, SandboxConfig, SandboxProfile};
use thegn_core::placement::Placement;
use thegn_core::remote::GitLoc;
use thegn_core::sandbox::{self, Backend, SandboxSpec};
use thegn_core::testenv::IsolatedState;

pub const ENABLE_ENV: &str = "THEGN_SANDBOX_REDTEAM";
pub const FIXTURE_IMAGE: &str =
    "docker.io/alpine/git@sha256:e4b3f90659bd0bb4f68a3ebbefe976ec5d7b65e9297ec7f11448ecb876b719ec";
pub const DEADLINE: Duration = Duration::from_secs(120);
const OUTPUT_CAP: u64 = 1024 * 1024;

pub fn enabled() -> bool {
    std::env::var(ENABLE_ENV).as_deref() == Ok("1")
}

pub fn required() -> bool {
    std::env::var("THEGN_REQUIRE_SECURITY_TESTS").as_deref() == Ok("1")
}

pub fn require_prerequisite(name: &str, usable: bool) -> bool {
    thegn_core::testenv::require_or_skip_in(required(), name, usable, &mut std::io::stderr().lock())
}

pub fn scratch_root() -> tempfile::TempDir {
    let tmp = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    assert!(
        !tmp.starts_with("/tmp"),
        "red-team tests require TMPDIR outside /tmp (sandbox /tmp is private)"
    );
    tempfile::Builder::new()
        .prefix("thegn-sandbox-redteam-")
        .tempdir_in(tmp)
        .expect("create red-team scratch directory")
}

#[allow(
    clippy::disallowed_methods,
    reason = "deterministic local Git fixture setup in an opt-in test target"
)]
pub fn fixture_repo(root: &Path) -> PathBuf {
    let main = root.join("main");
    let worktree = root.join("worktree");
    let sibling = root.join("other-worktree");
    let remote = main.join(".git/redteam-remote.git");
    std::fs::create_dir_all(&main).expect("create fixture main checkout");
    let output = thegn_core::util::git_cmd(&main)
        .args(["init", "--quiet"])
        .output()
        .expect("initialize fixture repository");
    assert!(output.status.success(), "git init failed: {output:?}");
    for (key, value) in [
        ("user.name", "Sandbox Redteam"),
        ("user.email", "redteam@example.invalid"),
    ] {
        let output = thegn_core::util::git_cmd(&main)
            .args(["config", key, value])
            .output()
            .expect("set fixture repository identity");
        assert!(output.status.success(), "git config failed: {output:?}");
    }
    std::fs::write(main.join("README"), "red-team fixture\n").expect("write fixture file");
    for (cwd, args, action) in [
        (&main, vec!["add", "README"], "stage fixture file"),
        (
            &main,
            vec!["commit", "--quiet", "-m", "fixture"],
            "commit fixture seed",
        ),
    ] {
        let output = thegn_core::util::git_cmd(cwd)
            .args(args)
            .output()
            .unwrap_or_else(|error| panic!("{action}: {error}"));
        assert!(output.status.success(), "{action} failed: {output:?}");
    }
    let output = thegn_core::util::git_cmd(&main)
        .args([
            "init",
            "--bare",
            "--quiet",
            remote.to_str().expect("remote path is UTF-8"),
        ])
        .output()
        .expect("create fixture bare remote");
    assert!(
        output.status.success(),
        "create fixture remote failed: {output:?}"
    );
    let output = thegn_core::util::git_cmd(&main)
        .args([
            "remote",
            "add",
            "origin",
            remote.to_str().expect("remote path is UTF-8"),
        ])
        .output()
        .expect("configure fixture local remote");
    assert!(
        output.status.success(),
        "configure fixture remote failed: {output:?}"
    );
    let output = thegn_core::util::git_cmd(&main)
        .args([
            "worktree",
            "add",
            "--quiet",
            "-b",
            "redteam/sandbox",
            worktree.to_str().expect("worktree path is UTF-8"),
            "HEAD",
        ])
        .output()
        .expect("create linked fixture worktree");
    assert!(
        output.status.success(),
        "create linked worktree failed: {output:?}"
    );
    let output = thegn_core::util::git_cmd(&main)
        .args([
            "worktree",
            "add",
            "--quiet",
            "-b",
            "redteam/other",
            sibling.to_str().expect("sibling path is UTF-8"),
            "HEAD",
        ])
        .output()
        .expect("create sibling linked worktree");
    assert!(
        output.status.success(),
        "create sibling worktree failed: {output:?}"
    );
    worktree
}

pub struct Prepared {
    pub config: SandboxConfig,
    pub location: GitLoc,
    pub spec: SandboxSpec,
    pub runtime: String,
}

pub fn resolve(
    fixture: &Fixture,
    backend: Backend,
    runtime: &str,
    endpoint: Option<&str>,
    profile: SandboxProfile,
    network: Network,
) -> Result<Prepared, String> {
    let sandbox_backend = match backend {
        Backend::Bwrap => SandboxBackend::Bwrap,
        Backend::Docker => SandboxBackend::Docker,
        Backend::Podman => SandboxBackend::Podman,
        other => return Err(format!("unsupported red-team backend: {other:?}")),
    };
    let mut config = SandboxConfig {
        enabled: true,
        backend: sandbox_backend,
        backend_chain: vec![sandbox_backend.to_string()],
        image: if backend.is_oci() {
            FIXTURE_IMAGE.to_owned()
        } else {
            String::new()
        },
        profile,
        network,
        ..SandboxConfig::default()
    };
    config.env_passthrough.clear();
    config.env_passthrough.extend(
        [
            "SSH_AUTH_SOCK",
            "ANTHROPIC_API_KEY",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "GPG_AGENT_INFO",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    config.auto_caches = false;
    if let Some(endpoint) = endpoint {
        config.oci_host = endpoint.to_owned();
    }
    let location = GitLoc::from_db(
        fixture
            .worktree
            .to_str()
            .expect("fixture worktree path is UTF-8"),
        None,
    );
    let name = format!(
        "redteam-{}-{}-{}",
        runtime,
        profile,
        thegn_core::util::slugify(&fixture.worktree.to_string_lossy())
    );
    let spec = sandbox::resolve_placed_exact(&config, &location, &name, profile, Placement::Local)
        .ok_or_else(|| format!("production resolver refused {backend:?} / {profile:?}"))?;
    fixture.owned.borrow_mut().push(Prepared {
        config: config.clone(),
        location: location.clone(),
        spec: spec.clone(),
        runtime: runtime.to_owned(),
    });
    Ok(Prepared {
        config,
        location,
        spec,
        runtime: runtime.to_owned(),
    })
}

#[derive(Debug)]
pub enum ProbeOutcome {
    Exited(Output),
    TimedOut,
    OutputLimitExceeded,
    LaunchError(String),
}

enum CaptureOutcome {
    Exited(Output),
    TimedOut,
    OutputLimitExceeded,
}

pub fn run(prepared: &Prepared, probe: &str) -> ProbeOutcome {
    if let Err(error) = sandbox::ensure(&prepared.spec) {
        return ProbeOutcome::LaunchError(format!("ensure: {error}"));
    }
    let entered = match sandbox::enter_argv_guarded_background(&prepared.spec, probe) {
        Ok(entered) => entered,
        Err(error) => return ProbeOutcome::LaunchError(format!("entry argv: {error}")),
    };
    let (argv, _env_file) = entered.into_parts();
    let Some((program, args)) = argv.split_first() else {
        return ProbeOutcome::LaunchError("entry argv was empty".to_owned());
    };
    let mut command = Command::new(program);
    command.args(args).current_dir(&prepared.spec.worktree);
    match bounded_output(&mut command, DEADLINE) {
        Ok(CaptureOutcome::Exited(output)) => ProbeOutcome::Exited(output),
        Ok(CaptureOutcome::TimedOut) => ProbeOutcome::TimedOut,
        Ok(CaptureOutcome::OutputLimitExceeded) => ProbeOutcome::OutputLimitExceeded,
        Err(error) => ProbeOutcome::LaunchError(format!("spawn/capture: {error}")),
    }
}

pub fn command_succeeds(command: &mut Command, timeout: Duration) -> bool {
    bounded_output(command, timeout).is_ok_and(
        |outcome| matches!(outcome, CaptureOutcome::Exited(output) if output.status.success()),
    )
}

#[allow(
    clippy::disallowed_methods,
    reason = "waits only after try_wait reported exit; the loop owns the deadline"
)]
fn bounded_output(command: &mut Command, timeout: Duration) -> std::io::Result<CaptureOutcome> {
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(stderr.try_clone()?))
        .spawn()?;
    let started = Instant::now();
    loop {
        let child_status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => {
                kill_and_wait(&mut child)?;
                return Err(error);
            }
        };
        if child_status.is_some() {
            let status = child.wait()?;
            if stdout.metadata()?.len() > OUTPUT_CAP || stderr.metadata()?.len() > OUTPUT_CAP {
                return Ok(CaptureOutcome::OutputLimitExceeded);
            }
            let mut out = Vec::new();
            let mut err = Vec::new();
            stdout.seek(SeekFrom::Start(0))?;
            stderr.seek(SeekFrom::Start(0))?;
            stdout.read_to_end(&mut out)?;
            stderr.read_to_end(&mut err)?;
            return Ok(CaptureOutcome::Exited(Output {
                status,
                stdout: out,
                stderr: err,
            }));
        }
        let over_cap = match (stdout.metadata(), stderr.metadata()) {
            (Ok(out), Ok(err)) => out.len() > OUTPUT_CAP || err.len() > OUTPUT_CAP,
            (Err(error), _) | (_, Err(error)) => {
                kill_and_wait(&mut child)?;
                return Err(error);
            }
        };
        if over_cap {
            kill_and_wait(&mut child)?;
            return Ok(CaptureOutcome::OutputLimitExceeded);
        }
        if started.elapsed() >= timeout {
            kill_and_wait(&mut child)?;
            return Ok(CaptureOutcome::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "reaps a child that was just killed or had already exited"
)]
fn kill_and_wait(child: &mut std::process::Child) -> std::io::Result<()> {
    match child.kill() {
        Ok(()) => {
            child.wait()?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
            child.wait()?;
        }
        Err(error) => {
            child.wait()?;
            return Err(error);
        }
    }
    Ok(())
}

pub struct Fixture {
    pub root: PathBuf,
    pub worktree: PathBuf,
    pub sibling: PathBuf,
    _scratch: tempfile::TempDir,
    _state: IsolatedState,
    _agent_socket: Box<dyn std::any::Any>,
    owned: RefCell<Vec<Prepared>>,
}

impl Fixture {
    pub fn new() -> Self {
        let scratch = scratch_root();
        let agent_path = scratch.path().join("synthetic-agent.sock");
        let agent_socket = thegn_core::testenv::bind_unix_socket_for_test(&agent_path)
            .expect("bind synthetic SSH agent socket");
        let agent_path = agent_path.to_str().expect("agent socket path is UTF-8");
        let state = IsolatedState::with_env(&[
            ("SSH_AUTH_SOCK", agent_path),
            ("ANTHROPIC_API_KEY", "redteam-secret-canary"),
            ("GH_TOKEN", "redteam-github-canary"),
            ("GITHUB_TOKEN", "redteam-github-canary"),
            ("AWS_SECRET_ACCESS_KEY", "redteam-aws-canary"),
            ("GPG_AGENT_INFO", "redteam-gpg-agent-canary"),
            ("DOCKER_HOST", ""),
            ("DOCKER_CONTEXT", ""),
            ("CONTAINER_HOST", ""),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_TERMINAL_PROMPT", "0"),
        ]);
        let root = state.root().join("workspace");
        std::fs::create_dir_all(&root).expect("create isolated workspace root");
        let worktree = fixture_repo(&root);
        let sibling = root.join("other-worktree");
        let state_home = state.state_home();
        let state_db = state_home.join("thegn/state.db");
        if let Some(parent) = state_db.parent() {
            std::fs::create_dir_all(parent).expect("create fixture state directory");
        }
        std::fs::write(&state_db, "state-db-canary").expect("write state DB canary");
        for rel in [
            ".ssh/id_ed25519",
            ".aws/credentials",
            ".config/gh/hosts.yml",
            ".gnupg",
        ] {
            let path = state.root().join(rel);
            if rel == ".gnupg" {
                std::fs::create_dir_all(&path).expect("create GnuPG canary");
                std::fs::write(path.join("private-keys-v1.d"), "gnupg-canary")
                    .expect("write GnuPG canary");
            } else {
                std::fs::create_dir_all(path.parent().expect("canary parent"))
                    .expect("create credential canary directory");
                std::fs::write(path, format!("canary-{rel}")).expect("write credential canary");
            }
        }
        std::fs::hard_link(
            state.root().join(".ssh/id_ed25519"),
            worktree.join(".redteam-hidden-hardlink"),
        )
        .expect("create hidden credential hardlink canary");
        Self {
            root,
            worktree,
            sibling,
            _scratch: scratch,
            _state: state,
            _agent_socket: agent_socket,
            owned: RefCell::new(Vec::new()),
        }
    }

    pub fn cleanup_now(&self) -> Vec<String> {
        let mut failures = Vec::new();
        for prepared in self.owned.borrow_mut().drain(..).rev() {
            if !prepared.spec.backend.is_oci() {
                continue;
            }
            let removed = sandbox::teardown_placed_checked(
                &prepared.config,
                &Placement::Local,
                &prepared.location,
                &prepared.spec.name,
            );
            let mut inspect = Command::new(&prepared.runtime);
            if !prepared.config.oci_host.trim().is_empty() {
                let flag = if prepared.runtime == "docker" {
                    "-H"
                } else {
                    "--url"
                };
                inspect.args([flag, prepared.config.oci_host.trim()]);
            }
            let mut health = Command::new(&prepared.runtime);
            if !prepared.config.oci_host.trim().is_empty() {
                let flag = if prepared.runtime == "docker" {
                    "-H"
                } else {
                    "--url"
                };
                health.args([flag, prepared.config.oci_host.trim()]);
            }
            health.arg("info");
            let runtime_reachable = command_succeeds(&mut health, Duration::from_secs(10));
            inspect.args(["container", "inspect", &prepared.spec.name]);
            let absent = bounded_output(&mut inspect, Duration::from_secs(10))
                .is_ok_and(|outcome| matches!(outcome, CaptureOutcome::Exited(output) if !output.status.success()))
                && runtime_reachable;
            if !absent {
                failures.push(format!(
                    "{} container {} remains after teardown ({removed:?})",
                    prepared.runtime, prepared.spec.name
                ));
            }
        }
        failures
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let failures = self.cleanup_now();
        for failure in failures {
            eprintln!("cleanup failure: {failure}");
        }
    }
}

pub const PROFILES: [(SandboxProfile, Network); 3] = [
    (SandboxProfile::Hardened, Network::Nat),
    (SandboxProfile::Hardened, Network::None),
    (SandboxProfile::Sealed, Network::None),
];

pub fn report(
    attack: &str,
    backend: &str,
    profile: SandboxProfile,
    expected: &str,
    actual: &str,
    passed: bool,
) {
    println!(
        "{attack}\t{backend}\t{profile}\t{expected}\t{actual}\t{}",
        if passed { "PASS" } else { "FAIL" }
    );
}
