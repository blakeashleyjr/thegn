//! Shared real-backend fixtures for the opt-in local sandbox red-team suites.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use thegn_core::config::{Network, SandboxBackend, SandboxConfig, SandboxProfile};
use thegn_core::placement::Placement;
use thegn_core::remote::GitLoc;
use thegn_core::sandbox::{self, Backend, SandboxSpec};

pub const ENABLE_ENV: &str = "THEGN_SANDBOX_REDTEAM";

pub fn enabled() -> bool {
    std::env::var(ENABLE_ENV).as_deref() == Ok("1")
        || std::env::var("THEGN_REQUIRE_SECURITY_TESTS").as_deref() == Ok("1")
}

pub fn backend_present(name: &str) -> bool {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .any(|dir| dir.join(name).is_file())
}

pub fn require_backend(name: &str) -> bool {
    let present = backend_present(name);
    if !thegn_core::testenv::require_or_skip(name, present) {
        return false;
    }
    present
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

pub fn fixture_repo(root: &Path) -> PathBuf {
    let worktree = root.join("worktree");
    std::fs::create_dir_all(&worktree).expect("create fixture worktree");
    let output = thegn_core::util::git_cmd(&worktree)
        .args(["init", "--quiet"])
        .output()
        .expect("initialize fixture repository");
    assert!(output.status.success(), "git init failed: {output:?}");
    for (key, value) in [
        ("user.name", "Sandbox Redteam"),
        ("user.email", "redteam@example.invalid"),
    ] {
        let output = thegn_core::util::git_cmd(&worktree)
            .args(["config", key, value])
            .output()
            .expect("set fixture repository identity");
        assert!(output.status.success(), "git config failed: {output:?}");
    }
    std::fs::write(worktree.join("README"), "red-team fixture\n").expect("write fixture file");
    worktree
}

pub fn resolve(
    worktree: &Path,
    backend: Backend,
    profile: SandboxProfile,
    network: Network,
) -> SandboxSpec {
    let sandbox_backend = match backend {
        Backend::Bwrap => SandboxBackend::Bwrap,
        Backend::Docker => SandboxBackend::Docker,
        Backend::Podman => SandboxBackend::Podman,
        other => panic!("unsupported red-team backend: {other:?}"),
    };
    let config = SandboxConfig {
        enabled: true,
        backend: sandbox_backend,
        backend_chain: vec![sandbox_backend.to_string()],
        image: if backend.is_oci() {
            "docker.io/library/alpine:latest".to_owned()
        } else {
            String::new()
        },
        profile,
        network,
        ..SandboxConfig::default()
    };
    let location = GitLoc::from_db(
        worktree.to_str().expect("fixture worktree path is UTF-8"),
        None,
    );
    sandbox::resolve_placed_exact(
        &config,
        &location,
        "sandbox-redteam",
        profile,
        Placement::Local,
    )
    .unwrap_or_else(|| panic!("production resolver refused {backend:?} / {profile:?}"))
}

pub fn run(spec: &SandboxSpec, worktree: &Path, probe: &str) -> Output {
    sandbox::ensure(spec).expect("production sandbox ensure failed");
    let argv = sandbox::enter_argv(spec, probe).expect("production sandbox argv refused");
    let (program, args) = argv.split_first().expect("sandbox argv has a program");
    Command::new(program)
        .args(args)
        .current_dir(worktree)
        .output()
        .expect("spawn production sandbox argv")
}

pub fn cleanup(worktree: &Path) {
    sandbox::teardown_by_path(&worktree.to_string_lossy());
}

pub struct Fixture {
    pub root: tempfile::TempDir,
    pub worktree: PathBuf,
}

impl Fixture {
    pub fn new() -> Self {
        let root = scratch_root();
        let worktree = fixture_repo(root.path());
        Self { root, worktree }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        cleanup(&self.worktree);
    }
}

pub const PROFILES: [(SandboxProfile, Network); 3] = [
    (SandboxProfile::Hardened, Network::Nat),
    (SandboxProfile::Hardened, Network::None),
    (SandboxProfile::Sealed, Network::None),
];

pub fn report(attack: &str, backend: &str, profile: SandboxProfile, expected: &str, passed: bool) {
    println!(
        "{attack}\t{backend}\t{profile}\t{expected}\t{}\t{}",
        if passed { expected } else { "allowed" },
        if passed { "PASS" } else { "FAIL" }
    );
}
