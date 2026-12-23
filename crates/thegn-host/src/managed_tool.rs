//! Host-side acquisition for [`thegn_core::managed_tool`] specs.
//!
//! `thegn-core` decides *which* tier resolves a tool, *which* release asset
//! matches the platform, and *whether* an install is needed — but it carries no
//! HTTP client. This module performs the side effect: npm and Cargo installs
//! for `Npm` and `Cargo` sources, or a GitHub-release download + `chmod +x` for
//! `GithubRelease`.
//! It runs off the event loop (the CLI path, or `spawn_blocking` when the
//! compositor provisions a tool) exactly as the managed pi install does — never
//! on the loop — and surfaces failures rather than degrading silently.

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::{NamedTempFile, TempDir};
use thegn_core::managed_tool::{Arch, ManagedTool, Os, Source};
use thegn_core::{msg, util};

/// Ceiling for a managed-tool setup subprocess (`npm install`, `pi install`,
/// `cargo install`). Generous — a cold npm/cargo fetch can legitimately run for
/// minutes — but bounds an infinite hang: a stalled registry/network otherwise
/// wedges `thegn agent setup`, `debug setup`, and (via the sprite `managed_pi`
/// provisioning step) the sandbox-creation loading screen forever.
const SETUP_CMD_TIMEOUT: Duration = Duration::from_secs(600); // 10 min

/// Release downloads are deliberately unavailable until maintainers review
/// and ship a digest for each `(tool, version, asset)` tuple. Never fetch a
/// checksum beside the executable: it would have the same trust as the asset.
/// TODO(THE-182): add reviewed SHA-256 values for every managed release asset.
const TRUSTED_RELEASE_DIGESTS: &[(&str, &str, &str, &str)] = &[
    (
        "agent-browser",
        "v0.45.0",
        "agent-browser-linux-x64",
        "5eff2baaabb337ec728e4571ccfb228ad1fb6babce529fcaf7a6062fcdec6087",
    ),
    (
        "agent-browser",
        "v0.45.0",
        "agent-browser-linux-arm64",
        "dcdab91ae7ce8ee3bd6a189e3e5ce41b8f713e4b07c25cb18506b984960cd224",
    ),
    (
        "agent-browser",
        "v0.45.0",
        "agent-browser-darwin-x64",
        "4696167af4c90394c1cd1da78d461f39bd074d3e0d686ac57cf67b29e28b2171",
    ),
    (
        "agent-browser",
        "v0.45.0",
        "agent-browser-darwin-arm64",
        "bdd665cddefcc61488e0ffe383d7aee33d47b7a6b5b36dc75ae10d1e827826f7",
    ),
];

const AGENT_BROWSER_VERSION: &str = "v0.45.0";

const DOWNLOAD_LIMIT: u64 = 128 * 1024 * 1024;
const EXTRACTED_FILE_LIMIT: u64 = 64 * 1024 * 1024;
const DOWNLOAD_TOTAL_TIMEOUT: Duration = Duration::from_secs(120);
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PROVENANCE_RECORD_LIMIT: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProvenanceCheck {
    Verified,
    Missing,
    Mismatch(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProvenanceStatus {
    NotApplicable,
    NotInstalled,
    Verified,
    MissingRecord,
    Mismatch(String),
}

impl ProvenanceStatus {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::NotApplicable => "not-applicable",
            Self::NotInstalled => "not-installed",
            Self::Verified => "verified",
            Self::MissingRecord => "missing",
            Self::Mismatch(_) => "mismatch",
        }
    }

    pub(crate) fn reason(&self) -> Option<&str> {
        match self {
            Self::Mismatch(reason) => Some(reason),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum InstalledStep {
    Use,
    Reinstall,
    Refuse(String),
}

fn record_mode_ok(mode: Option<u32>) -> bool {
    mode.is_none_or(|mode| mode & 0o077 == 0)
}

fn installed_step(check: ProvenanceCheck) -> InstalledStep {
    match check {
        ProvenanceCheck::Verified => InstalledStep::Use,
        ProvenanceCheck::Missing => InstalledStep::Reinstall,
        ProvenanceCheck::Mismatch(reason) => InstalledStep::Refuse(reason),
    }
}

fn check_installed_provenance(
    managed: &Path,
    tool: &ManagedTool,
    source: &str,
    package: &str,
    bin_rel: &Path,
) -> ProvenanceCheck {
    let record_path = managed.join(".thegn-provenance.json");
    let mut file = match thegn_core::fsperm::open_regular_file_nofollow(&record_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ProvenanceCheck::Missing;
        }
        Err(error) => {
            return ProvenanceCheck::Mismatch(format!(
                "install record is not a regular file: {error}"
            ));
        }
    };
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            return ProvenanceCheck::Mismatch(format!(
                "inspect install record permissions: {error}"
            ));
        }
    };
    let mode = thegn_core::fsperm::mode_bits_from_metadata(&metadata);
    if !record_mode_ok(mode) {
        return ProvenanceCheck::Mismatch("install record is readable by other users".to_owned());
    }

    let mut bytes = Vec::new();
    if let Err(error) = std::io::Read::by_ref(&mut file)
        .take(PROVENANCE_RECORD_LIMIT)
        .read_to_end(&mut bytes)
    {
        return ProvenanceCheck::Mismatch(format!("read install record: {error}"));
    }
    if bytes.len() as u64 >= PROVENANCE_RECORD_LIMIT {
        return ProvenanceCheck::Mismatch("install record exceeds the 64 KiB limit".to_owned());
    }
    let record: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(record) => record,
        Err(error) => {
            return ProvenanceCheck::Mismatch(format!("install record is not valid JSON: {error}"));
        }
    };
    let expected_fields = [
        ("schema", serde_json::json!(1)),
        ("tool", serde_json::json!(tool.name.as_str())),
        ("source", serde_json::json!(source)),
        ("package", serde_json::json!(package)),
        ("version", serde_json::json!(tool.version.as_str())),
        ("binary", serde_json::json!(bin_rel.to_string_lossy())),
    ];
    for (field, expected) in expected_fields {
        let found = record
            .get(field)
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if found != expected {
            return ProvenanceCheck::Mismatch(format!(
                "install record {field} is {found:?}, expected {expected:?}"
            ));
        }
    }

    let staged = match verify_staged_binary(managed, bin_rel) {
        Ok(staged) => staged,
        Err(error) => return ProvenanceCheck::Mismatch(format!("{error:#}")),
    };
    let expected_target = record
        .get("binary_target")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let expected_sha256 = record
        .get("binary_sha256")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if expected_target != serde_json::json!(staged.target_rel.to_string_lossy())
        || expected_sha256 != serde_json::json!(staged.sha256.as_str())
    {
        return ProvenanceCheck::Mismatch(
            "installed binary does not match its install record (sha256 or target changed)"
                .to_owned(),
        );
    }
    ProvenanceCheck::Verified
}

fn provenance_source(tool: &ManagedTool) -> Option<(&'static str, &str)> {
    match &tool.source {
        Source::GithubRelease { .. } => None,
        Source::Npm { package } => Some(("npm", package)),
        Source::Cargo { crate_name } => Some(("cargo", crate_name)),
    }
}

fn provenance_status_at(tool: &ManagedTool, managed: &Path, bin_rel: &Path) -> ProvenanceStatus {
    let Some((source, package)) = provenance_source(tool) else {
        return ProvenanceStatus::NotApplicable;
    };
    if let Err(error) = std::fs::symlink_metadata(managed.join(bin_rel))
        && error.kind() == std::io::ErrorKind::NotFound
    {
        return ProvenanceStatus::NotInstalled;
    }
    match check_installed_provenance(managed, tool, source, package, bin_rel) {
        ProvenanceCheck::Verified => ProvenanceStatus::Verified,
        ProvenanceCheck::Missing => ProvenanceStatus::MissingRecord,
        ProvenanceCheck::Mismatch(reason) => ProvenanceStatus::Mismatch(reason),
    }
}

pub(crate) fn installed_provenance(tool: &ManagedTool) -> ProvenanceStatus {
    let managed = tool.managed_dir();
    let bin_rel = match tool.bin_path().strip_prefix(&managed) {
        Ok(bin_rel) => bin_rel.to_path_buf(),
        Err(_) => {
            return ProvenanceStatus::Mismatch(
                "managed binary is outside its install directory".to_owned(),
            );
        }
    };
    provenance_status_at(tool, &managed, &bin_rel)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostInstall {
    Refuse,
    AllowUnsafe,
}

fn installer_bwrap_argv(
    staging: &Path,
    install_home: &Path,
    host_home: Option<&Path>,
    hide: &[PathBuf],
    toolchain_ro: &[PathBuf],
    inner: &[OsString],
) -> Vec<OsString> {
    let mut argv = vec![
        "--die-with-parent".into(),
        "--new-session".into(),
        "--unshare-all".into(),
        "--tmpfs".into(),
        "/".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
    ];
    for dir in [
        "/tmp",
        "/var",
        "/var/tmp",
        "/run",
        "/run/user",
        "/home",
        "/etc",
        "/etc/ssl",
        "/etc/ca-certificates",
        "/nix",
    ] {
        argv.extend(["--dir".into(), dir.into()]);
    }
    // The installer needs executable runtimes and trusted CA data, not a view
    // of arbitrary host files. Bind only common runtime roots and metadata.
    for path in [
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/etc/ssl/certs",
        "/etc/ca-certificates",
        "/etc/ld.so.cache",
        "/etc/nsswitch.conf",
        "/etc/passwd",
        "/etc/group",
        "/nix/store",
    ] {
        let path = Path::new(path);
        if path.exists() {
            argv.extend([
                "--ro-bind".into(),
                path.as_os_str().to_owned(),
                path.as_os_str().to_owned(),
            ]);
        }
    }
    for dir in hide {
        if let Some(parent) = dir.parent() {
            argv.extend(["--dir".into(), parent.as_os_str().to_owned()]);
        }
        argv.extend(["--tmpfs".into(), dir.as_os_str().to_owned()]);
    }
    if let Some(host_home) = host_home {
        if let Some(parent) = host_home.parent() {
            argv.extend(["--dir".into(), parent.as_os_str().to_owned()]);
        }
        argv.extend(["--tmpfs".into(), host_home.as_os_str().to_owned()]);
    }
    for path in toolchain_ro {
        argv.extend([
            "--ro-bind".into(),
            path.as_os_str().to_owned(),
            path.as_os_str().to_owned(),
        ]);
    }
    argv.extend([
        "--bind".into(),
        staging.as_os_str().to_owned(),
        staging.as_os_str().to_owned(),
        "--bind".into(),
        install_home.as_os_str().to_owned(),
        install_home.as_os_str().to_owned(),
        "--chdir".into(),
        staging.as_os_str().to_owned(),
        "--".into(),
    ]);
    argv.extend_from_slice(inner);
    argv
}

fn installer_hidden_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/tmp")];
    for path in [Path::new("/var/tmp"), Path::new("/run/user")] {
        if path.is_dir() {
            dirs.push(path.to_path_buf());
        }
    }
    dirs
}

fn installer_toolchain_dirs(
    path_var: Option<&OsStr>,
    host_home: Option<&Path>,
    rustup_home: Option<&Path>,
    tool_bin: Option<&Path>,
) -> Vec<PathBuf> {
    let Some(host_home) = host_home else {
        return Vec::new();
    };
    // The tool path is canonicalized, so compare it against the canonical home
    // too (macOS: `/var` and `/tmp` are symlinks into `/private`), and bind the
    // prefix under the home spelling every other entry uses.
    let canonical_home = host_home.canonicalize().ok();
    let mut dirs = Vec::new();
    if let Some(path_var) = path_var {
        for path in std::env::split_paths(path_var) {
            if toolchain_dir_inside_home(&path, host_home, canonical_home.as_deref()) {
                dirs.push(path);
            }
        }
    }
    if let Some(rustup_home) = rustup_home
        && toolchain_dir_inside_home(rustup_home, host_home, canonical_home.as_deref())
    {
        dirs.push(rustup_home.to_path_buf());
    }
    if let Some(tool_bin) = tool_bin
        && let Ok(canonical) = tool_bin.canonicalize()
        && let Some(prefix) = canonical.parent().and_then(Path::parent)
        && let Some(relative) = prefix.strip_prefix(host_home).ok().or_else(|| {
            canonical_home
                .as_deref()
                .and_then(|home| prefix.strip_prefix(home).ok())
        })
        && !relative.as_os_str().is_empty()
        && (prefix.join("bin/node").exists() || prefix.join("lib/node_modules").is_dir())
    {
        dirs.push(host_home.join(relative));
    }
    let mut unique = Vec::new();
    for path in dirs {
        if !unique.contains(&path) {
            unique.push(path);
        }
    }
    unique
}

/// Whether `path` names a real directory strictly below the host home. The
/// spelling alone is not enough: a `..` component or a symlink can make a
/// home-prefixed entry resolve to the home itself (or outside it), which would
/// bind every host secret read-only into the installer sandbox.
fn toolchain_dir_inside_home(path: &Path, host_home: &Path, canonical_home: Option<&Path>) -> bool {
    let Ok(relative) = path.strip_prefix(host_home) else {
        return false;
    };
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
        || !path.is_dir()
    {
        return false;
    }
    let Ok(canonical) = path.canonicalize() else {
        return false;
    };
    let home = canonical_home.unwrap_or(host_home);
    canonical.starts_with(home) && canonical != home
}

fn usable_bwrap() -> Option<PathBuf> {
    thegn_core::sandbox_userns::usable_path()
}

#[derive(Debug)]
struct InstallerUncontained {
    what: String,
    name: String,
    /// Whether the install came from `thegn mcp install`, the only verb that
    /// accepts `--unsafe-host-install`. Debug setup, launch, and attach can
    /// also reach the managed tier, but have no such option.
    mcp_remedy: bool,
}

impl std::fmt::Display for InstallerUncontained {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let linux = std::env::consts::OS == "linux";
        let why = if linux {
            "bubblewrap (bwrap) with user namespaces is not usable here"
        } else {
            "containment is unavailable on this platform"
        };
        write!(
            f,
            "refusing to run the {} installer for `{}` uncontained: {why}, and npm install scripts / cargo build.rs would run with your host files; ",
            self.what, self.name
        )?;
        if linux {
            f.write_str("install bwrap, or ")?;
        }
        if self.mcp_remedy {
            write!(
                f,
                "rerun interactively with `thegn mcp install {} --unsafe-host-install`",
                self.name
            )
        } else {
            write!(
                f,
                "install the `bs` executable yourself and put it on PATH or set [managed_tools.{}].path; then retry `thegn debug run` or `thegn debug attach`",
                self.name
            )
        }
    }
}

/// Retarget a refused-uncontained error at callers that have no
/// `--unsafe-host-install` option, leaving every other error untouched.
fn without_mcp_remedy(mut error: anyhow::Error) -> anyhow::Error {
    if let Some(refusal) = error.downcast_mut::<InstallerUncontained>() {
        refusal.mcp_remedy = false;
    }
    error
}

impl std::error::Error for InstallerUncontained {}

fn installer_containment(
    bwrap: Option<PathBuf>,
    host_install: HostInstall,
    what: String,
    name: &str,
) -> Result<Option<PathBuf>> {
    match host_install {
        HostInstall::Refuse => bwrap.map(Some).ok_or_else(|| {
            InstallerUncontained {
                what,
                name: name.to_owned(),
                mcp_remedy: true,
            }
            .into()
        }),
        HostInstall::AllowUnsafe => {
            msg::warn(&format!(
                "running the {what} installer WITHOUT containment (--unsafe-host-install)"
            ));
            Ok(None)
        }
    }
}

fn apply_offline_installer_policy(inner: &mut Vec<OsString>, host_install: HostInstall) {
    if matches!(host_install, HostInstall::Refuse)
        && inner.get(1).is_some_and(|arg| arg == "install")
    {
        inner.insert(2, OsString::from("--offline"));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallerContainment {
    Bwrap,
    HostUnsafe,
}

impl InstallerContainment {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bwrap => "bwrap",
            Self::HostUnsafe => "host-unsafe",
        }
    }
}

struct InstallerOptions<'a> {
    host_install: HostInstall,
    what: &'a str,
    tool_bin: Option<&'a Path>,
    bwrap_path: Option<PathBuf>,
}

fn installer_command(
    installer: &str,
    inner: &[OsString],
    staging: &Path,
    home: &Path,
    options: InstallerOptions<'_>,
) -> Result<(Command, InstallerContainment)> {
    let InstallerOptions {
        host_install,
        what,
        tool_bin,
        bwrap_path,
    } = options;
    let host_vars = std::env::vars_os().collect::<Vec<_>>();
    let host_home = resolved_host_home(&host_vars);
    let installer_kind = Path::new(installer)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("installer")
        .to_owned();
    let rustup_home = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| host_home.as_ref().map(|path| path.join(".rustup")));
    let toolchain = installer_toolchain_dirs(
        std::env::var_os("PATH").as_deref(),
        host_home.as_deref(),
        rustup_home.as_deref(),
        tool_bin,
    );
    let bwrap = installer_containment(bwrap_path, host_install, installer_kind, what)?;
    let containment = if bwrap.is_some() {
        InstallerContainment::Bwrap
    } else {
        InstallerContainment::HostUnsafe
    };
    let mut cmd = if let Some(bwrap) = bwrap {
        let argv = installer_bwrap_argv(
            staging,
            home,
            host_home.as_deref(),
            &installer_hidden_dirs(),
            &toolchain,
            inner,
        );
        let mut cmd = Command::new(bwrap);
        cmd.args(argv);
        cmd
    } else {
        let mut cmd = Command::new(installer);
        cmd.args(&inner[1..]);
        // Match the contained profile's `--chdir`: the caller's working
        // directory may be an untrusted checkout whose `rust-toolchain.toml`
        // (read by rustup proxies) or project config would steer the installer.
        cmd.current_dir(staging);
        cmd
    };
    cmd.env_clear()
        .envs(installer_env(host_vars, home, host_home.as_deref()));
    Ok((cmd, containment))
}

fn resolved_host_home(host: &[(OsString, OsString)]) -> Option<PathBuf> {
    resolved_host_home_with(host, account_home())
}

fn resolved_host_home_with(
    host: &[(OsString, OsString)],
    account_home: Option<PathBuf>,
) -> Option<PathBuf> {
    // Unix variable names are case-sensitive: a stray `home` must not stand in
    // for `HOME`. Windows names are case-insensitive.
    let from_env = |key: &str| {
        host.iter()
            .find(|(name, _)| {
                if cfg!(unix) {
                    name.as_os_str() == OsStr::new(key)
                } else {
                    name.to_string_lossy().eq_ignore_ascii_case(key)
                }
            })
            .map(|(_, value)| value)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute() && path != Path::new("/"))
    };
    #[cfg(not(unix))]
    let platform_home = from_env("USERPROFILE");
    #[cfg(unix)]
    let platform_home = None;
    from_env("HOME")
        .or(platform_home)
        .or(account_home)
        .filter(|path| path.is_absolute() && path != Path::new("/"))
}

#[cfg(unix)]
fn account_home() -> Option<PathBuf> {
    let mut buffer_len = 16 * 1024;
    loop {
        let mut record = std::mem::MaybeUninit::<libc::passwd>::zeroed();
        let mut result = std::ptr::null_mut();
        let mut buffer = vec![0_u8; buffer_len];
        // SAFETY: `record` and `buffer` are writable for the duration of the
        // call, and `result` is initialized by libc before it is read.
        let status = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                record.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE && buffer_len < 1024 * 1024 {
            buffer_len *= 2;
            continue;
        }
        if status != 0 || result.is_null() {
            return None;
        }
        // SAFETY: successful getpwuid_r initialized the record and its `pw_dir`
        // points into the live buffer above.
        let record = unsafe { record.assume_init() };
        if record.pw_dir.is_null() {
            return None;
        }
        let home = unsafe { std::ffi::CStr::from_ptr(record.pw_dir) };
        return Some(PathBuf::from(std::ffi::OsString::from_vec(
            home.to_bytes().to_vec(),
        )));
    }
}

#[cfg(not(unix))]
fn account_home() -> Option<PathBuf> {
    None
}

/// Output retained per stream for diagnostics: the first and last bytes only.
/// Everything in between is read (so the child never blocks on a full pipe)
/// and counted, but dropped.
const KEEP_HEAD: usize = 4096;
const KEEP_TAIL: usize = 4096;

/// Limits for one bounded subprocess run. Production uses `Limits::setup`;
/// tests shrink the durations.
#[derive(Clone, Copy)]
struct Limits {
    /// One total deadline from spawn to the direct child's exit.
    timeout: Duration,
    /// Grace between the group SIGTERM and the group SIGKILL.
    term_grace: Duration,
    /// How long to wait for the readers to reach EOF once the whole process
    /// group has been killed.
    read_grace: Duration,
}

impl Limits {
    fn setup() -> Self {
        Self {
            timeout: SETUP_CMD_TIMEOUT,
            term_grace: Duration::from_secs(2),
            read_grace: Duration::from_secs(2),
        }
    }
}

/// Typed failure of a bounded subprocess run.
#[derive(Debug)]
enum RunError {
    Spawn(std::io::Error),
    Timeout {
        secs: u64,
        tail: String,
    },
    Nonzero {
        status: ExitStatus,
        tail: String,
    },
    Wait(std::io::Error),
    /// A process outside the owned group (it escaped via its own session)
    /// still holds an output pipe, so the reader could not reach EOF.
    PipeHeld {
        tail: String,
    },
    /// SIGINT/SIGTERM arrived (CLI): the group was stopped and reaped.
    Interrupted {
        tail: String,
    },
    /// Members of the owned group outlived SIGKILL plus the settle bound
    /// (uninterruptible sleep, or not observable): fail closed.
    GroupSurvived {
        tail: String,
    },
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "could not start: {e}"),
            Self::Timeout { secs, tail } => {
                write!(f, "timed out after {secs}s (process tree killed){tail}")
            }
            Self::Nonzero { status, tail } => write!(f, "exited with {status}{tail}"),
            Self::Wait(e) => write!(f, "wait/kill failed: {e}"),
            Self::Interrupted { tail } => write!(f, "interrupted (process tree killed){tail}"),
            Self::GroupSurvived { tail } => write!(
                f,
                "process-group members survived SIGKILL; the tree may still be running{tail}"
            ),
            Self::PipeHeld { tail } => write!(
                f,
                "an escaped process kept the output pipe open; output truncated{tail}"
            ),
        }
    }
}

impl std::error::Error for RunError {}

/// Bounded head+tail retention of one stream.
#[derive(Default)]
struct Capture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
}

impl Capture {
    fn push(&mut self, chunk: &[u8]) {
        self.total += chunk.len() as u64;
        let room = KEEP_HEAD.saturating_sub(self.head.len());
        let (to_head, rest) = chunk.split_at(room.min(chunk.len()));
        self.head.extend_from_slice(to_head);
        // Only the last KEEP_TAIL bytes of `rest` can survive.
        let rest = &rest[rest.len().saturating_sub(KEEP_TAIL)..];
        self.tail.extend(rest);
        while self.tail.len() > KEEP_TAIL {
            self.tail.pop_front();
        }
    }

    fn retained(&self) -> usize {
        self.head.len() + self.tail.len()
    }

    /// Redacted, lossy-UTF-8 rendering with an elision marker.
    fn render(&self) -> String {
        let tail: Vec<u8> = self.tail.iter().copied().collect();
        let kept = self.retained() as u64;
        let mut head = String::from_utf8_lossy(&self.head).into_owned();
        let mut tail = String::from_utf8_lossy(&tail).into_owned();
        if self.total <= kept {
            head.push_str(&tail);
            return thegn_core::ci_log::redact(head.trim());
        }
        // Cut both halves to line boundaries and redact them separately, so a
        // secret straddling the elision can never leave a readable fragment.
        // A retained boundary fragment may have lost the credential prefix
        // needed by pattern redaction. Keep only complete head lines and
        // discard the tail: its PEM state may have begun in the elided bytes.
        if let Some(i) = head.rfind('\n') {
            head.truncate(i);
        } else {
            head.clear();
        }
        tail.clear();
        format!(
            "{}\n[... {} bytes elided ...]\n{}",
            thegn_core::ci_log::redact(head.trim()),
            self.total - kept,
            thegn_core::ci_log::redact(tail.trim())
        )
    }
}

struct Captured {
    stdout: Capture,
    stderr: Capture,
    /// A process that escaped the owned group (own session) still held an
    /// output pipe after a clean exit; the tree was killed but output may be
    /// truncated.
    pipe_held: bool,
}

fn tail_text(out: &Capture, err: &Capture) -> String {
    let body = [err.render(), out.render()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if body.is_empty() {
        body
    } else {
        format!(": {body}")
    }
}

fn rendered_setup_output(captured: &Captured) -> String {
    [captured.stdout.render(), captured.stderr.render()]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// How a `thegn_proc` run ended, reduced to what decides the `RunError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndKind {
    Spawn,
    Supervise,
    TimedOut,
    Cancelled,
    OutputLimit,
    LeaderExited,
}

/// What became of the leader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaderKind {
    Succeeded,
    Failed,
    /// Reaping failed, or the leader was handed off unreaped.
    Unreaped,
}

/// A failed run, before its payload (error, status, tail) is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    Spawn,
    /// The leader could not be observed (or an impossible output cap fired):
    /// the group identity was not ours, so the outcome is unknown.
    Unobserved,
    TimedOut,
    Interrupted,
    GroupSurvived,
    Unreaped,
    PipeHeld,
    Nonzero,
}

/// The outcome of one bounded run. `Ok(pipe_held)` on success. Precedence:
/// spawn, observation, deadline, interrupt, survivors, reap, then the exit
/// status — a pipe that never reached EOF turns a nonzero exit into
/// `Failure::PipeHeld` and marks a clean exit `pipe_held`.
fn verdict(end: EndKind, survivors: bool, leader: LeaderKind, eof: bool) -> Result<bool, Failure> {
    match end {
        EndKind::Spawn => return Err(Failure::Spawn),
        EndKind::Supervise | EndKind::OutputLimit => return Err(Failure::Unobserved),
        EndKind::TimedOut => return Err(Failure::TimedOut),
        EndKind::Cancelled => return Err(Failure::Interrupted),
        EndKind::LeaderExited => {}
    }
    if survivors {
        return Err(Failure::GroupSurvived);
    }
    match (leader, eof) {
        (LeaderKind::Unreaped, _) => Err(Failure::Unreaped),
        (LeaderKind::Failed, false) => Err(Failure::PipeHeld),
        (LeaderKind::Failed, true) => Err(Failure::Nonzero),
        (LeaderKind::Succeeded, eof) => Ok(!eof),
    }
}

fn end_kind(end: &thegn_proc::End) -> EndKind {
    match end {
        thegn_proc::End::Spawn(_) => EndKind::Spawn,
        thegn_proc::End::Supervise(_) => EndKind::Supervise,
        thegn_proc::End::TimedOut => EndKind::TimedOut,
        thegn_proc::End::Cancelled => EndKind::Cancelled,
        thegn_proc::End::OutputLimit(_) => EndKind::OutputLimit,
        thegn_proc::End::LeaderExited => EndKind::LeaderExited,
    }
}

fn leader_kind(leader: &thegn_proc::Leader) -> LeaderKind {
    match leader {
        thegn_proc::Leader::Reaped(status) if status.success() => LeaderKind::Succeeded,
        thegn_proc::Leader::Reaped(_) => LeaderKind::Failed,
        thegn_proc::Leader::ReapFailed(_)
        | thegn_proc::Leader::Detached
        | thegn_proc::Leader::NotSpawned => LeaderKind::Unreaped,
    }
}

/// Run `cmd` to completion inside an owned process group / Job Object with one
/// total deadline (`thegn_proc`). Both pipes are drained to EOF (the child
/// never blocks on a full pipe) while only a bounded head/tail is retained;
/// Output is retained and redacted before CLI presentation (never stdout,
/// which carries machine data such as `--json`). The whole tree is killed on
/// timeout, interrupt, and right after the direct child exits (so a descendant holding a pipe cannot
/// outlive the call). A process that escaped the group and still holds a pipe
/// is cut off after `read_grace` (`RunError::PipeHeld`, or
/// `Captured::pipe_held` on a clean exit).
// Off-loop only (CLI / spawn_blocking): `thegn_proc::run*` blocks.
#[cfg(test)]
fn run_bounded(cmd: &mut Command, limits: Limits, tee: bool) -> Result<Captured, RunError> {
    static NO_CANCEL: AtomicBool = AtomicBool::new(false);
    // CLI: the child lives in its own group, which the terminal's Ctrl-C no
    // longer reaches, so record SIGINT/SIGTERM and stop the group ourselves.
    let interrupt = tee.then(crate::platform::InterruptGuard::install);
    let cancel = interrupt.as_ref().map_or(&NO_CANCEL, |g| g.flag());
    run_bounded_with_cancel(cmd, limits, cancel)
}

/// `run_bounded` with an explicit cancel flag: setting it stops the group
/// and yields `RunError::Interrupted`.
fn run_bounded_with_cancel(
    cmd: &mut Command,
    limits: Limits,
    cancel: &AtomicBool,
) -> Result<Captured, RunError> {
    let proc_limits = thegn_proc::Limits {
        stdout: thegn_proc::Stream::Consume,
        stderr: thegn_proc::Stream::Consume,
        quiesce_after_leader: Some(Duration::ZERO),
        term_grace: limits.term_grace,
        kill_settle: Duration::from_secs(2),
        reader_grace: limits.read_grace,
        ..thegn_proc::Limits::silent(limits.timeout)
    };
    let mut stdout = Capture::default();
    let mut stderr = Capture::default();
    let run = thegn_proc::run_consuming_streams(
        cmd,
        &proc_limits,
        cancel,
        &mut |which: thegn_proc::Which, bytes: &[u8]| match which {
            thegn_proc::Which::Stdout => stdout.push(bytes),
            thegn_proc::Which::Stderr => stderr.push(bytes),
        },
    );
    let outcome = verdict(
        end_kind(&run.end),
        run.group == thegn_proc::GroupState::Survivors,
        leader_kind(&run.leader),
        run.stdout.eof && run.stderr.eof,
    );
    let failure = match outcome {
        Ok(pipe_held) => {
            return Ok(Captured {
                stdout,
                stderr,
                pipe_held,
            });
        }
        Err(failure) => failure,
    };
    let detail = run
        .error()
        .map_or_else(|| "bounded run failed".to_owned(), |e| e.to_string());
    let tail = tail_text(&stdout, &stderr);
    Err(match failure {
        Failure::Spawn | Failure::Unobserved => match run.end {
            thegn_proc::End::Spawn(e) => RunError::Spawn(e),
            thegn_proc::End::Supervise(e) => RunError::Wait(e),
            _ => RunError::Wait(std::io::Error::other(detail)),
        },
        Failure::TimedOut => RunError::Timeout {
            secs: limits.timeout.as_secs(),
            tail,
        },
        Failure::Interrupted => RunError::Interrupted { tail },
        Failure::GroupSurvived => RunError::GroupSurvived { tail },
        Failure::Unreaped => match run.leader {
            thegn_proc::Leader::ReapFailed(e) => RunError::Wait(e),
            _ => RunError::Wait(std::io::Error::other(detail)),
        },
        Failure::PipeHeld => RunError::PipeHeld { tail },
        Failure::Nonzero => match run.exit_status() {
            Some(status) => RunError::Nonzero { status, tail },
            None => RunError::Wait(std::io::Error::other(detail)),
        },
    })
}

/// Run a setup subprocess. Setup commands are **non-interactive**: stdin is
/// `/dev/null` and git/ssh credential prompts are disabled, because the child
/// runs in its own process group (a background group that opens `/dev/tty`
/// would be stopped by SIGTTIN until the deadline). On the CLI, SIGINT/SIGTERM
/// are forwarded to that group. Because output is piped, tools that draw
/// progress bars on a TTY (npm, cargo) fall back to plain line output. Output
/// is always captured (bounded, redacted) and the whole process tree is owned
/// and killed on deadline; on the CLI the
/// bounded redacted output is shown after the process exits, while under the
/// TUI it is logged so npm progress never paints over the alt-screen frame.
/// Shared by the pi setup and generic tool installs. `fail` is the message
/// when the child exits non-zero. Bounded by `SETUP_CMD_TIMEOUT`.
// CLI path or off-loop (sprite provisioning runs it from spawn_blocking); the
// blocking wait never happens on the event loop.
pub fn run_setup_cmd(mut cmd: Command, ctx: &str, fail: &str) -> Result<()> {
    run_setup_cmd_with_stderr(&mut cmd, ctx, fail, &mut std::io::stderr())
}

fn run_setup_cmd_with_stderr(
    cmd: &mut Command,
    ctx: &str,
    fail: &str,
    stderr: &mut dyn Write,
) -> Result<()> {
    let tui = msg::tui_active();
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("GIT_ASKPASS", "true")
        .env("npm_config_progress", "false");
    static NO_CANCEL: AtomicBool = AtomicBool::new(false);
    let interrupt = (!tui).then(crate::platform::InterruptGuard::install);
    let cancel = interrupt.as_ref().map_or(&NO_CANCEL, |guard| guard.flag());
    match run_bounded_with_cancel(cmd, Limits::setup(), cancel) {
        Ok(c) => {
            if c.pipe_held {
                tracing::warn!(
                    target: "thegn::provision",
                    cmd = ctx,
                    "setup succeeded but a process outside the owned group held an output pipe; captured output may be truncated"
                );
                anyhow::bail!(
                    "{ctx}: an escaped process held an output pipe; refusing promotion because process-tree cleanup is uncertain"
                );
            }
            if tui && (c.stdout.total > 0 || c.stderr.total > 0) {
                tracing::debug!(
                    target: "thegn::provision",
                    cmd = ctx,
                    stdout = %c.stdout.render(),
                    stderr = %c.stderr.render(),
                    "managed-tool setup subprocess output (captured; not painted on the frame)"
                );
            } else if !tui {
                let output = rendered_setup_output(&c);
                if !output.is_empty() {
                    let _ = writeln!(stderr, "{output}");
                }
            }
            Ok(())
        }
        Err(error) => {
            if !tui {
                let _ = writeln!(stderr, "{ctx}: {error}");
            }
            match error {
                RunError::Nonzero { tail, .. } => Err(anyhow::anyhow!("{fail}{tail}")),
                RunError::Spawn(e) => Err(anyhow::Error::new(e).context(ctx.to_string())),
                e => Err(anyhow::anyhow!("{ctx}: {e}")),
            }
        }
    }
}

/// Keep installer subprocesses away from credentials and control variables
/// inherited by thegn. The explicit HOME-backed locations keep package-manager
/// configuration and caches inside the private install workspace.
fn installer_env<I>(host: I, home: &Path, host_home: Option<&Path>) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut env = Vec::new();
    let mut rustup_home_present = false;
    for (key, value) in host {
        let Some(key_text) = key.to_str() else {
            continue;
        };
        let keep = key_text.eq_ignore_ascii_case("PATH")
            || key_text.eq_ignore_ascii_case("LANG")
            || key_text
                .get(..3)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("LC_"))
            || key_text.eq_ignore_ascii_case("TERM")
            || matches!(
                key_text.to_ascii_lowercase().as_str(),
                "ssl_cert_file"
                    | "ssl_cert_dir"
                    | "nix_ssl_cert_file"
                    | "rustup_home"
                    | "rustup_toolchain"
                    | "systemroot"
                    | "pathext"
                    | "userprofile"
                    | "appdata"
                    | "localappdata"
                    | "comspec"
            );
        // rustup on Unix reads only the exact `RUSTUP_HOME`; a lowercase
        // spelling must not suppress the default below.
        let names_rustup_home = if cfg!(unix) {
            key_text == "RUSTUP_HOME"
        } else {
            key_text.eq_ignore_ascii_case("RUSTUP_HOME")
        };
        if names_rustup_home {
            rustup_home_present = true;
        }
        if keep {
            env.push((key, value));
        }
    }
    if !rustup_home_present && let Some(real_home) = host_home {
        env.push((
            OsString::from("RUSTUP_HOME"),
            real_home.join(".rustup").into_os_string(),
        ));
    }
    env.extend([
        (OsString::from("HOME"), home.as_os_str().to_owned()),
        (
            OsString::from("CARGO_HOME"),
            home.join("cargo").into_os_string(),
        ),
        (
            OsString::from("npm_config_userconfig"),
            home.join("npmrc").into_os_string(),
        ),
        (
            OsString::from("npm_config_cache"),
            home.join("npm-cache").into_os_string(),
        ),
        (OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0")),
        (
            OsString::from("SSH_ASKPASS_REQUIRE"),
            OsString::from("never"),
        ),
        (OsString::from("GIT_ASKPASS"), OsString::from("true")),
        (
            OsString::from("npm_config_progress"),
            OsString::from("false"),
        ),
    ]);
    env
}

fn valid_npm_package(value: &str) -> bool {
    if value.len() > 214 || value.is_empty() {
        return false;
    }
    let name = if let Some(scoped) = value.strip_prefix('@') {
        let Some((scope, package)) = scoped.split_once('/') else {
            return false;
        };
        if !valid_npm_component(scope) {
            return false;
        }
        package
    } else {
        value
    };
    valid_npm_component(name) && !name.contains('/')
}

fn valid_npm_component(value: &str) -> bool {
    !value.is_empty()
        && (value.as_bytes()[0].is_ascii_lowercase() || value.as_bytes()[0].is_ascii_digit())
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'.' | b'_' | b'~' | b'-')
        })
}

fn valid_crate_name(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_exact_version(value: &str) -> bool {
    let (without_build, build_valid) = match value.split_once('+') {
        Some((before, build)) => (before, valid_semver_suffix(build)),
        None => (value, true),
    };
    if !build_valid {
        return false;
    }
    let (core, prerelease_valid) = match without_build.split_once('-') {
        Some((core, prerelease)) => (core, valid_semver_prerelease(prerelease)),
        None => (without_build, true),
    };
    prerelease_valid && core.split('.').count() == 3 && core.split('.').all(valid_semver_number)
}

fn valid_semver_number(value: &str) -> bool {
    !value.is_empty()
        && (value == "0" || !value.starts_with('0'))
        && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn valid_semver_suffix(value: &str) -> bool {
    !value.is_empty()
        && value.split('.').all(|identifier| {
            !identifier.is_empty()
                && identifier
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn valid_semver_prerelease(value: &str) -> bool {
    !value.is_empty()
        && value.split('.').all(|identifier| {
            !identifier.is_empty()
                && identifier
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && (!identifier.bytes().all(|byte| byte.is_ascii_digit())
                    || valid_semver_number(identifier))
        })
}

fn installer_workspace(managed: &Path, name: &str) -> Result<(TempDir, TempDir)> {
    let parent = managed
        .parent()
        .context("managed tool directory has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let home = tempfile::Builder::new()
        .prefix(".thegn-install-home-")
        .tempdir_in(parent)
        .with_context(|| format!("create private installer home in {}", parent.display()))?;
    let staging = tempfile::Builder::new()
        .prefix(&format!(".{name}.staging-"))
        .tempdir_in(parent)
        .with_context(|| format!("create staging directory in {}", parent.display()))?;
    Ok((home, staging))
}

struct StagedBinary {
    target_rel: PathBuf,
    sha256: String,
}

fn sha256_file(mut file: std::fs::File) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 32 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(thegn_core::util::hex_lower(hasher.finalize()))
}

fn verify_staged_binary(staging: &Path, bin_rel: &Path) -> Result<StagedBinary> {
    let expected = staging.join(bin_rel);
    let staging_canon = std::fs::canonicalize(staging)
        .with_context(|| format!("canonicalize staging directory {}", staging.display()))?;
    let resolved = std::fs::canonicalize(&expected).with_context(|| {
        format!(
            "installer did not produce expected binary {}",
            expected.display()
        )
    })?;
    anyhow::ensure!(
        resolved.starts_with(&staging_canon),
        "installer binary {} resolves outside its staging directory: {}",
        bin_rel.display(),
        resolved.display()
    );
    let mut link = expected.clone();
    for _ in 0..40 {
        let metadata = std::fs::symlink_metadata(&link)
            .with_context(|| format!("inspect installer binary {}", bin_rel.display()))?;
        if !metadata.file_type().is_symlink() {
            break;
        }
        let target = std::fs::read_link(&link)
            .with_context(|| format!("read installer binary symlink {}", bin_rel.display()))?;
        anyhow::ensure!(
            !target.is_absolute(),
            "installer binary {} is an absolute symlink; refusing",
            bin_rel.display()
        );
        link = link
            .parent()
            .context("installer binary symlink has no parent")?
            .join(target);
    }
    let file = thegn_core::fsperm::open_regular_file_nofollow(&resolved)
        .with_context(|| format!("open staged binary {}", resolved.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            file.metadata()?.permissions().mode() & 0o111 != 0,
            "staged binary {} is not executable",
            bin_rel.display()
        );
    }
    let target_rel = resolved
        .strip_prefix(&staging_canon)
        .context("resolved installer binary is outside its canonical staging directory")?
        .to_path_buf();
    Ok(StagedBinary {
        target_rel,
        sha256: sha256_file(file)?,
    })
}

fn validate_stage_root(staging: &Path, source: &str) -> Result<()> {
    let allowed: &[&str] = match source {
        "npm" => &["node_modules", "package-lock.json"],
        "cargo" => &["bin", ".crates.toml", ".crates2.json"],
        _ => anyhow::bail!("unknown managed installer source {source}"),
    };
    for entry in std::fs::read_dir(staging)
        .with_context(|| format!("list installer staging directory {}", staging.display()))?
    {
        let entry = entry.context("read installer staging entry")?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .context("installer output has a non-UTF-8 root name")?;
        anyhow::ensure!(
            allowed.contains(&name),
            "installer created unexpected staged entry {name:?}"
        );
        let metadata = std::fs::symlink_metadata(entry.path())
            .with_context(|| format!("inspect staged entry {name:?}"))?;
        if matches!(name, "node_modules" | "bin") {
            anyhow::ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "staged runtime root {name:?} is not a real directory"
            );
        } else {
            anyhow::ensure!(
                metadata.is_file() && !metadata.file_type().is_symlink(),
                "staged metadata {name:?} is not a regular file"
            );
        }
    }
    Ok(())
}

fn provenance_record(
    staging: &Path,
    tool: &ManagedTool,
    source: &'static str,
    package: &str,
    bin_rel: &Path,
    staged: &StagedBinary,
    containment: InstallerContainment,
) -> Result<serde_json::Value> {
    let lockfile_names: &[&str] = match source {
        "npm" => &["package-lock.json"],
        "cargo" => &[".crates.toml", ".crates2.json"],
        _ => anyhow::bail!("unknown managed installer source {source}"),
    };
    let mut lockfiles = Vec::new();
    for name in lockfile_names {
        let path = staging.join(name);
        let file = match thegn_core::fsperm::open_regular_file_nofollow(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(anyhow::Error::new(error)
                    .context(format!("open installer lock manifest {}", path.display())));
            }
        };
        lockfiles.push(serde_json::json!({
            "path": name,
            "sha256": sha256_file(file)?,
        }));
    }
    let installed_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before UNIX epoch")?
        .as_millis();
    let installed_at_ms =
        u64::try_from(installed_at_ms).context("installer timestamp exceeds u64 milliseconds")?;
    Ok(serde_json::json!({
        "schema": 1,
        "tool": &tool.name,
        "source": source,
        "package": package,
        "version": &tool.version,
        "binary": bin_rel.to_string_lossy(),
        "binary_target": staged.target_rel.to_string_lossy(),
        "binary_sha256": &staged.sha256,
        "lockfiles": lockfiles,
        "containment": containment.as_str(),
        "installed_at_ms": installed_at_ms,
    }))
}

fn write_provenance(staging: &Path, record: &serde_json::Value) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(record).context("serialize installer provenance")?;
    let anchor = staging
        .parent()
        .context("managed-tool staging directory has no parent")?;
    let name = staging
        .file_name()
        .context("managed-tool staging directory has no filename")?;
    thegn_core::fsperm::ensure_private_dir_beneath(anchor, Path::new(name))
        .and_then(|dir| dir.write_owner_only_atomic(".thegn-provenance.json", &bytes))
        .context("write managed-tool installer provenance")?;
    Ok(())
}

fn promote_staging(staging: &Path, managed: &Path, bin_rel: &Path) -> Result<()> {
    promote_staging_with_cleanup(staging, managed, bin_rel, |previous| {
        std::fs::remove_dir_all(previous)
    })
}

/// `promote_staging` with the removal of the swapped-out previous install
/// injected. Once the exchange has published the new install, failing to
/// delete the old copy is only a leftover to warn about: reporting it as an
/// install failure would leave the live, verified install unmarked.
fn promote_staging_with_cleanup<F>(
    staging: &Path,
    managed: &Path,
    bin_rel: &Path,
    remove_previous: F,
) -> Result<()>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    let expected = staging.join(bin_rel);
    std::fs::symlink_metadata(&expected).with_context(|| {
        format!(
            "installer did not produce expected binary {}",
            expected.display()
        )
    })?;
    let parent = managed
        .parent()
        .context("managed tool directory has no parent")?;
    let staging_name = staging
        .file_name()
        .and_then(OsStr::to_str)
        .context("staging directory has no valid name")?;
    let managed_name = managed
        .file_name()
        .and_then(OsStr::to_str)
        .context("managed tool directory has no valid name")?;
    match std::fs::symlink_metadata(managed) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "managed install is not a real directory"
            );
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            {
                use nix::fcntl::{RenameFlags, renameat2};
                let parent_dir = std::fs::File::open(parent)
                    .with_context(|| format!("open managed install parent {}", parent.display()))?;
                renameat2(
                    &parent_dir,
                    staging_name,
                    &parent_dir,
                    managed_name,
                    RenameFlags::RENAME_EXCHANGE,
                )
                .map_err(|error| anyhow::anyhow!("rename exchange failed: {error}"))
                .context("atomically exchange staged and managed tool directories")?;
                if let Err(error) = remove_previous(staging) {
                    tracing::warn!(
                        target: "thegn::provision",
                        path = %staging.display(),
                        %error,
                        "could not remove previous managed-tool install"
                    );
                }
                Ok(())
            }
            #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
            {
                drop(remove_previous);
                anyhow::bail!(
                    "atomic replacement of an existing managed install is unavailable on this platform"
                )
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::rename(staging, managed).with_context(|| {
                format!(
                    "publish staged managed-tool install to {}",
                    managed.display()
                )
            })
        }
        Err(error) => Err(anyhow::Error::new(error)
            .context(format!("inspect managed install {}", managed.display()))),
    }
}

#[cfg(test)]
fn promote_staging_with_rename<F>(
    staging: &Path,
    managed: &Path,
    bin_rel: &Path,
    mut rename: F,
) -> Result<()>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let expected = staging.join(bin_rel);
    std::fs::symlink_metadata(&expected).with_context(|| {
        format!(
            "installer did not produce expected binary {}",
            expected.display()
        )
    })?;
    let parent = managed
        .parent()
        .context("managed tool directory has no parent")?;
    let name = managed
        .file_name()
        .and_then(OsStr::to_str)
        .context("managed tool directory has no valid name")?;
    let old = tempfile::Builder::new()
        .prefix(&format!(".{name}.old-"))
        .tempdir_in(parent)
        .with_context(|| format!("reserve old install name in {}", parent.display()))?;
    let reserved_path = old.path().to_path_buf();
    std::fs::remove_dir(&reserved_path)
        .with_context(|| format!("release {}", reserved_path.display()))?;
    // Any later rename failure must leave the previous install untouched.
    let old_path = old.keep();
    let had_old = match std::fs::symlink_metadata(managed) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(anyhow::Error::new(error)
                .context(format!("inspect managed install {}", managed.display())));
        }
    };
    if had_old {
        rename(managed, &old_path)
            .with_context(|| format!("move previous install {}", managed.display()))?;
    }
    if let Err(error) = rename(staging, managed) {
        if had_old && let Err(restore_error) = rename(&old_path, managed) {
            return Err(anyhow::anyhow!(
                "promote staged install failed: {error}; restoring previous install failed: {restore_error}"
            ));
        }
        return Err(anyhow::Error::new(error).context("promote staged managed-tool install"));
    }
    if had_old && let Err(error) = std::fs::remove_dir_all(&old_path) {
        tracing::warn!(target: "thegn::provision", path = %old_path.display(), %error, "could not remove previous managed-tool install");
    }
    Ok(())
}

/// The managed tools thegn knows about, for Doctor reporting and explicit
/// setup actions.
pub fn known() -> Vec<ManagedTool> {
    vec![
        thegn_core::debug::bs_tool(),
        thegn_core::difft::difft_tool(),
        agent_browser_tool(),
    ]
}

/// The pinned native agent-browser CLI. This declares a downloadable binary;
/// calling this function or listing it in `known` never downloads Chrome.
fn agent_browser_tool() -> ManagedTool {
    agent_browser_tool_for(cfg!(target_env = "musl"))
}

fn agent_browser_tool_for(linux_musl: bool) -> ManagedTool {
    let mut assets = vec![
        thegn_core::managed_tool::AssetRule {
            os: Os::Macos,
            arch: Arch::X64,
            asset: "agent-browser-darwin-x64".to_string(),
        },
        thegn_core::managed_tool::AssetRule {
            os: Os::Macos,
            arch: Arch::Arm64,
            asset: "agent-browser-darwin-arm64".to_string(),
        },
    ];
    if !linux_musl {
        assets.extend([
            thegn_core::managed_tool::AssetRule {
                os: Os::Linux,
                arch: Arch::X64,
                asset: "agent-browser-linux-x64".to_string(),
            },
            thegn_core::managed_tool::AssetRule {
                os: Os::Linux,
                arch: Arch::Arm64,
                asset: "agent-browser-linux-arm64".to_string(),
            },
        ]);
    }
    ManagedTool::github(
        "agent-browser",
        "vercel-labs/agent-browser",
        AGENT_BROWSER_VERSION,
        assets,
    )
    .with_path_fallbacks(&["agent-browser"])
}

/// Acquire a tool's binary into its managed dir — the raw fetch, without the
/// `needs_install` gate or version-marker write (callers own those, so the pi
/// setup can preserve its exact ordering). `Npm` and `Cargo` run their
/// installers under bubblewrap; `GithubRelease` downloads the platform asset
/// and marks it executable.
#[cfg(test)]
pub fn acquire(tool: &ManagedTool, host_install: HostInstall) -> Result<()> {
    acquire_with_bwrap(tool, host_install, usable_bwrap())
}

fn acquire_with_bwrap(
    tool: &ManagedTool,
    host_install: HostInstall,
    bwrap_path: Option<PathBuf>,
) -> Result<()> {
    match &tool.source {
        Source::Npm { package } => {
            anyhow::ensure!(
                thegn_core::managed_tool::valid_tool_name(&tool.name),
                "invalid tool name: {:?}",
                tool.name
            );
            anyhow::ensure!(
                valid_npm_package(package),
                "invalid npm package: {package:?}"
            );
            anyhow::ensure!(
                valid_exact_version(&tool.version),
                "invalid version: {:?}",
                tool.version
            );
            let managed = tool.managed_dir();
            let bin_rel = tool
                .bin_path()
                .strip_prefix(&managed)
                .context("managed binary is outside its install directory")?
                .to_path_buf();
            let (home, staging) = installer_workspace(&managed, &tool.name)?;
            anyhow::ensure!(
                util::have("npm"),
                "npm not found — needed to install {package}@{}. \
                 Install Node/npm, or put the tool on PATH.",
                tool.version
            );
            let installer = util::which_path("npm").context(format!(
                "npm not found — needed to install {package}@{}. Install Node/npm, or put the tool on PATH.",
                tool.version
            ))?;
            let mut inner = vec![
                OsString::from(installer.clone()),
                OsString::from("install"),
                OsString::from("--prefix"),
                staging.path().as_os_str().to_owned(),
                OsString::from(format!("{package}@{}", tool.version)),
            ];
            apply_offline_installer_policy(&mut inner, host_install);
            let (cmd, containment) = installer_command(
                &installer,
                &inner,
                staging.path(),
                home.path(),
                InstallerOptions {
                    host_install,
                    what: &tool.name,
                    tool_bin: Some(Path::new(&installer)),
                    bwrap_path: bwrap_path.clone(),
                },
            )?;
            run_setup_cmd(
                cmd,
                &format!("npm install {package}@{}", tool.version),
                &format!("npm install {package}@{} failed", tool.version),
            )?;
            validate_stage_root(staging.path(), "npm")?;
            let staged = verify_staged_binary(staging.path(), &bin_rel)?;
            let record = provenance_record(
                staging.path(),
                tool,
                "npm",
                package,
                &bin_rel,
                &staged,
                containment,
            )?;
            write_provenance(staging.path(), &record)?;
            promote_staging(staging.path(), &managed, &bin_rel)?;
            let _staging_path = staging.keep();
            drop(home);
            Ok(())
        }
        Source::Cargo { crate_name } => {
            anyhow::ensure!(
                thegn_core::managed_tool::valid_tool_name(&tool.name),
                "invalid tool name: {:?}",
                tool.name
            );
            anyhow::ensure!(
                valid_crate_name(crate_name),
                "invalid crate name: {crate_name:?}"
            );
            anyhow::ensure!(
                valid_exact_version(&tool.version),
                "invalid version: {:?}",
                tool.version
            );
            let managed = tool.managed_dir();
            let bin_rel = tool
                .bin_path()
                .strip_prefix(&managed)
                .context("managed binary is outside its install directory")?
                .to_path_buf();
            let (home, staging) = installer_workspace(&managed, &tool.name)?;
            anyhow::ensure!(
                util::have("cargo"),
                "cargo not found — needed to install {crate_name} {}. \
                 Install the Rust toolchain, or put the tool on PATH.",
                tool.version
            );
            let installer = util::which_path("cargo").context(format!(
                "cargo not found — needed to install {crate_name} {}. Install the Rust toolchain, or put the tool on PATH.",
                tool.version
            ))?;
            let mut inner = vec![
                OsString::from(installer.clone()),
                OsString::from("install"),
                OsString::from(crate_name),
                OsString::from("--version"),
                OsString::from(tool.version.as_str()),
                OsString::from("--root"),
                staging.path().as_os_str().to_owned(),
                OsString::from("--locked"),
            ];
            apply_offline_installer_policy(&mut inner, host_install);
            let (cmd, containment) = installer_command(
                &installer,
                &inner,
                staging.path(),
                home.path(),
                InstallerOptions {
                    host_install,
                    what: &tool.name,
                    tool_bin: None,
                    bwrap_path: bwrap_path.clone(),
                },
            )?;
            run_setup_cmd(
                cmd,
                &format!("cargo install {crate_name} --version {}", tool.version),
                &format!("cargo install {crate_name} {} failed", tool.version),
            )?;
            validate_stage_root(staging.path(), "cargo")?;
            let staged = verify_staged_binary(staging.path(), &bin_rel)?;
            let record = provenance_record(
                staging.path(),
                tool,
                "cargo",
                crate_name,
                &bin_rel,
                &staged,
                containment,
            )?;
            write_provenance(staging.path(), &record)?;
            promote_staging(staging.path(), &managed, &bin_rel)?;
            let _staging_path = staging.keep();
            drop(home);
            Ok(())
        }
        Source::GithubRelease { repo, .. } => {
            let os = Os::current().context("unsupported OS for a managed download")?;
            let arch =
                Arch::current().context("unsupported architecture for a managed download")?;
            let asset = tool.asset_for(os, arch).with_context(|| {
                format!(
                    "{}: no release asset for this platform/architecture",
                    tool.name
                )
            })?;
            let url = format!(
                "https://github.com/{repo}/releases/download/{}/{asset}",
                tool.version
            );
            acquire_github_release(tool, asset, &url)
        }
    }
}

fn acquire_github_release(tool: &ManagedTool, asset: &str, url: &str) -> Result<()> {
    let expected_digest = trusted_digest(&tool.name, &tool.version, asset).with_context(|| {
        format!(
            "no trusted SHA-256 pin for {} {} asset {asset}; refusing download",
            tool.name, tool.version
        )
    })?;
    acquire_github_release_with_digest(tool, asset, url, expected_digest)
}

fn acquire_github_release_with_digest(
    tool: &ManagedTool,
    asset: &str,
    url: &str,
    expected_digest: &str,
) -> Result<()> {
    let bin = tool.bin_path();
    let parent = bin.parent().context("managed binary path has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let download = download_to(url, parent, expected_digest)?;
    if is_archive(asset) {
        let extracted = extract_binary(download.path(), asset, &tool.name, parent)?;
        make_executable(extracted.path())?;
        extracted
            .persist(&bin)
            .map_err(|e| e.error)
            .with_context(|| format!("atomically install {}", bin.display()))?;
    } else {
        make_executable(download.path())?;
        download
            .persist(&bin)
            .map_err(|e| e.error)
            .with_context(|| format!("atomically install {}", bin.display()))?;
    }
    Ok(())
}

/// Ensure a tool is installed and its version marker recorded: gate on
/// [`ManagedTool::needs_install`], [`acquire`], then mark. The generic one-call
/// path for tools without a bespoke setup (the pi setup drives [`acquire`]
/// directly to preserve its seed/register ordering; the debugger uses this).
pub fn install(tool: &ManagedTool, force: bool) -> Result<()> {
    install_non_mcp_with_bwrap(tool, force, usable_bwrap())
}

fn install_non_mcp_with_bwrap(
    tool: &ManagedTool,
    force: bool,
    bwrap_path: Option<PathBuf>,
) -> Result<()> {
    install_inner(tool, force, HostInstall::Refuse, bwrap_path).map_err(without_mcp_remedy)
}

pub(crate) fn install_with(
    tool: &ManagedTool,
    force: bool,
    host_install: HostInstall,
) -> Result<()> {
    install_inner(tool, force, host_install, usable_bwrap())
}

fn install_inner(
    tool: &ManagedTool,
    force: bool,
    host_install: HostInstall,
    bwrap_path: Option<PathBuf>,
) -> Result<()> {
    anyhow::ensure!(
        thegn_core::managed_tool::valid_tool_name(&tool.name),
        "invalid tool name: {:?}",
        tool.name
    );
    if !tool.needs_install(force) {
        let Some((source, package)) = provenance_source(tool) else {
            return Ok(());
        };
        let managed = tool.managed_dir();
        let bin_rel = tool
            .bin_path()
            .strip_prefix(&managed)
            .context("managed binary is outside its install directory")?
            .to_path_buf();
        let provenance = check_installed_provenance(&managed, tool, source, package, &bin_rel);
        match installed_step(provenance) {
            InstalledStep::Use => return Ok(()),
            InstalledStep::Reinstall => {
                msg::info(&format!(
                    "{}: no install provenance record; reinstalling",
                    tool.name
                ));
            }
            InstalledStep::Refuse(reason) => {
                anyhow::bail!(
                    "managed tool `{}` failed its install provenance check: {reason}; refusing to use it (remove {} and reinstall)",
                    tool.name,
                    tool.managed_dir().display()
                );
            }
        }
    }
    acquire_with_bwrap(tool, host_install, bwrap_path)?;
    mark_installed(tool);
    Ok(())
}

/// Record the pinned version in the tool's marker file. Best-effort: the marker
/// is a cache (a missed write just triggers a reinstall next time), so its
/// failure must never fail the install.
pub fn mark_installed(tool: &ManagedTool) {
    let marker = tool.version_marker();
    let result = marker
        .parent()
        .and_then(|managed_dir| {
            let name = marker.file_name()?;
            Some((managed_dir, name))
        })
        .ok_or_else(|| std::io::Error::other("version marker has no parent or filename"))
        .and_then(|(managed_dir, name)| {
            let managed = tool.managed_dir();
            let parent = managed_dir
                .parent()
                .ok_or_else(|| std::io::Error::other("managed directory has no parent"))?;
            let rel = managed
                .file_name()
                .ok_or_else(|| std::io::Error::other("managed directory has no name"))?;
            let dir = thegn_core::fsperm::ensure_private_dir_beneath(parent, Path::new(rel))?;
            let name = name
                .to_str()
                .ok_or_else(|| std::io::Error::other("version marker name is not UTF-8"))?;
            dir.write_owner_only_atomic(name, tool.version.as_bytes())
                .map(|_| ())
        });
    if let Err(e) = result {
        tracing::debug!(
            target: "thegn::provision",
            tool = %tool.name,
            error = %e,
            "best-effort: failed to write managed-tool version marker"
        );
    }
}

/// Whether a release asset filename is an archive we must extract rather than a
/// raw binary to write directly.
fn is_archive(asset: &str) -> bool {
    let a = asset.to_ascii_lowercase();
    a.ends_with(".tar.gz") || a.ends_with(".tgz") || a.ends_with(".zip")
}

/// Look up a shipped SHA-256 pin; a missing pin means the download is refused.
fn trusted_digest(tool: &str, version: &str, asset: &str) -> Option<&'static str> {
    TRUSTED_RELEASE_DIGESTS
        .iter()
        .find(|(name, pinned_version, pinned_asset, _)| {
            *name == tool && *pinned_version == version && *pinned_asset == asset
        })
        .map(|(_, _, _, digest)| *digest)
}

/// Explain why a managed GitHub-release install cannot be performed on this
/// platform. Installer-sourced tools are unaffected by release pins.
pub(crate) fn managed_install_unavailable(tool: &ManagedTool) -> Option<String> {
    if !matches!(&tool.source, Source::GithubRelease { .. }) {
        return None;
    }
    let (Some(os), Some(arch)) = (Os::current(), Arch::current()) else {
        return Some(format!(
            "managed download unavailable: unsupported platform; put {} on PATH or set [managed_tools.{}] path",
            tool.name, tool.name
        ));
    };
    let Some(asset) = tool.asset_for(os, arch) else {
        return Some(format!(
            "managed download unavailable: no release asset for this platform; put {} on PATH or set [managed_tools.{}] path",
            tool.name, tool.name
        ));
    };
    trusted_digest(&tool.name, &tool.version, asset).is_none().then(|| {
        format!(
            "managed download disabled: no reviewed SHA-256 pin ships for {} {} ({}); put {} on PATH or set [managed_tools.{}] path",
            tool.name, tool.version, asset, tool.name, tool.name
        )
    })
}

/// Stream an asset into an owner-only temporary file, enforcing response and
/// body deadlines, a hard byte cap, and the shipped digest before returning it.
fn download_to(url: &str, dir: &Path, expected_digest: &str) -> Result<NamedTempFile> {
    let client = thegn_svc::blocking_reqwest_client_builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            let trusted_host = matches!(
                url.host_str(),
                Some(
                    "github.com"
                        | "objects.githubusercontent.com"
                        | "release-assets.githubusercontent.com"
                )
            );
            if attempt.previous().len() < 5 && url.scheme() == "https" && trusted_host {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
        .timeout(DOWNLOAD_TOTAL_TIMEOUT)
        .build()
        .context("build bounded release HTTP client")?;
    let mut response = client
        .get(url)
        .send()
        .with_context(|| format!("GET {url}"))?;
    anyhow::ensure!(
        response.status().is_success(),
        "download {url} failed: HTTP {} (redirect policy permits only HTTPS GitHub release hosts)",
        response.status()
    );
    if let Some(length) = response.content_length() {
        anyhow::ensure!(
            length <= DOWNLOAD_LIMIT,
            "download exceeds {DOWNLOAD_LIMIT} byte limit"
        );
    }
    let mut file = NamedTempFile::new_in(dir)
        .with_context(|| format!("create download in {}", dir.display()))?;
    let mut hasher = Sha256::new();
    let mut total = 0_u64;
    let mut buffer = [0_u8; 32 * 1024];
    loop {
        let count = response
            .read(&mut buffer)
            .context("read release response")?;
        if count == 0 {
            break;
        }
        total = total
            .checked_add(count as u64)
            .context("download byte count overflow")?;
        anyhow::ensure!(
            total <= DOWNLOAD_LIMIT,
            "download exceeds {DOWNLOAD_LIMIT} byte limit"
        );
        hasher.update(&buffer[..count]);
        file.write_all(&buffer[..count])
            .context("write release temporary file")?;
    }
    let actual = thegn_core::util::hex_lower(hasher.finalize());
    anyhow::ensure!(actual == expected_digest, "SHA-256 mismatch for {url}");
    file.as_file_mut()
        .sync_all()
        .context("sync release temporary file")?;
    Ok(file)
}

/// Read a gzip tar archive without extracting paths to the filesystem. Only a
/// single regular member with the requested basename is materialized. Pax and
/// GNU long-name headers are rejected as special files; check this limitation
/// before adding pins for macOS-built tarballs.
fn extract_binary(archive: &Path, asset: &str, want: &str, dir: &Path) -> Result<NamedTempFile> {
    anyhow::ensure!(
        asset.to_ascii_lowercase().ends_with(".tar.gz")
            || asset.to_ascii_lowercase().ends_with(".tgz"),
        "ZIP release extraction is disabled until a reviewed ZIP parser is available"
    );
    let input =
        std::fs::File::open(archive).with_context(|| format!("open {}", archive.display()))?;
    let mut tar = flate2::read::GzDecoder::new(input);
    let mut target = None;
    let mut seen = std::collections::HashSet::new();
    let mut entries = 0_usize;
    let mut expanded = 0_u64;
    let mut terminated = false;
    loop {
        let mut header = [0_u8; 512];
        match tar.read(&mut header[..1])? {
            0 => break,
            1 => tar.read_exact(&mut header[1..])?,
            _ => unreachable!(),
        }
        if header.iter().all(|byte| *byte == 0) {
            terminated = true;
            break;
        }
        entries += 1;
        anyhow::ensure!(entries <= 4096, "archive has too many members");
        let stored_checksum = tar_octal(&header[148..156])?;
        let checksum: u64 = header
            .iter()
            .enumerate()
            .map(|(index, byte)| {
                if (148..156).contains(&index) {
                    b' ' as u64
                } else {
                    *byte as u64
                }
            })
            .sum();
        anyhow::ensure!(stored_checksum == checksum, "invalid tar header checksum");
        let kind = header[156];
        let regular = kind == 0 || kind == b'0';
        let directory = kind == b'5';
        let path = tar_path(&header)?;
        anyhow::ensure!(safe_archive_path(&path), "unsafe archive path: {path}");
        let path_key = path.strip_suffix('/').unwrap_or(&path);
        anyhow::ensure!(
            seen.insert(path_key.to_string()),
            "duplicate archive member: {path}"
        );
        let size = tar_octal(&header[124..136])?;
        expanded = expanded
            .checked_add(size)
            .context("archive size overflow")?;
        anyhow::ensure!(
            expanded <= DOWNLOAD_LIMIT,
            "expanded archive exceeds {DOWNLOAD_LIMIT} byte limit"
        );
        anyhow::ensure!(
            regular || (directory && size == 0),
            "archive contains a link or special file: {path}"
        );
        anyhow::ensure!(
            size <= EXTRACTED_FILE_LIMIT,
            "archive member exceeds {EXTRACTED_FILE_LIMIT} byte limit"
        );
        let basename = Path::new(&path).file_name().and_then(|name| name.to_str());
        let is_wanted =
            regular && basename.is_some_and(|name| name == want || name == format!("{want}.exe"));
        if is_wanted {
            anyhow::ensure!(target.is_none(), "archive has duplicate executable targets");
            let mut output =
                NamedTempFile::new_in(dir).context("create extracted binary temporary file")?;
            copy_tar_payload(&mut tar, &mut output, size)?;
            target = Some(output);
        } else {
            skip_tar_payload(&mut tar, size)?;
        }
    }
    anyhow::ensure!(terminated, "tar archive has no end marker");
    let mut trailing = [0_u8; 32 * 1024];
    loop {
        let count = tar.read(&mut trailing).context("finish gzip tar stream")?;
        if count == 0 {
            break;
        }
        expanded = expanded
            .checked_add(count as u64)
            .context("archive size overflow")?;
        anyhow::ensure!(
            expanded <= DOWNLOAD_LIMIT,
            "expanded archive exceeds {DOWNLOAD_LIMIT} byte limit"
        );
        anyhow::ensure!(
            trailing[..count].iter().all(|byte| *byte == 0),
            "unexpected data after tar end marker"
        );
    }
    target.context(format!(
        "`{want}` not found as a regular member inside {asset}"
    ))
}

fn tar_octal(bytes: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(bytes).context("non-ASCII tar number")?;
    let text = text.trim_matches(|ch: char| ch == '\0' || ch == ' ');
    anyhow::ensure!(
        !text.is_empty() && text.bytes().all(|byte| (b'0'..=b'7').contains(&byte)),
        "invalid tar number"
    );
    u64::from_str_radix(text, 8).context("tar number overflow")
}

fn tar_field(bytes: &[u8]) -> Result<&str> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).context("non-UTF-8 tar path")
}

fn tar_path(header: &[u8; 512]) -> Result<String> {
    let name = tar_field(&header[..100])?;
    let prefix = if &header[257..263] == b"ustar\0" {
        tar_field(&header[345..500])?
    } else {
        ""
    };
    Ok(if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    })
}

fn safe_archive_path(path: &str) -> bool {
    let normalized = path.strip_suffix('/').unwrap_or(path);
    !normalized.is_empty()
        && !normalized.starts_with('/')
        && !normalized.contains('\\')
        && !normalized.contains(':')
        && normalized
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn copy_tar_payload(reader: &mut impl Read, output: &mut NamedTempFile, size: u64) -> Result<()> {
    let mut remaining = size;
    let mut buffer = [0_u8; 32 * 1024];
    while remaining > 0 {
        let chunk_len = remaining.min(buffer.len() as u64) as usize;
        let count = reader.read(&mut buffer[..chunk_len])?;
        anyhow::ensure!(count > 0, "truncated tar member");
        output
            .write_all(&buffer[..count])
            .context("write extracted binary")?;
        remaining -= count as u64;
    }
    skip_tar_padding(reader, size)
}

fn skip_tar_payload(reader: &mut impl Read, size: u64) -> Result<()> {
    let mut remaining = size;
    let mut buffer = [0_u8; 32 * 1024];
    while remaining > 0 {
        let chunk_len = remaining.min(buffer.len() as u64) as usize;
        let count = reader.read(&mut buffer[..chunk_len])?;
        anyhow::ensure!(count > 0, "truncated tar member");
        remaining -= count as u64;
    }
    skip_tar_padding(reader, size)
}

fn skip_tar_padding(reader: &mut impl Read, size: u64) -> Result<()> {
    let padding = (512 - size % 512) % 512;
    let mut bytes = [0_u8; 511];
    reader
        .read_exact(&mut bytes[..padding as usize])
        .context("truncated tar padding")
}

#[cfg(unix)]
pub(crate) fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).with_context(|| format!("chmod +x {}", path.display()))
}

#[cfg(not(unix))]
pub(crate) fn make_executable(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use flate2::Compression;
    use std::net::TcpListener;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    fn tar_header(path: &str, size: usize, kind: u8) -> [u8; 512] {
        let mut header = [0_u8; 512];
        header[..path.len()].copy_from_slice(path.as_bytes());
        let size_octal = format!("{size:011o}\0");
        header[124..136].copy_from_slice(size_octal.as_bytes());
        header[156] = kind;
        header[257..263].copy_from_slice(b"ustar\0");
        header[148..156].fill(b' ');
        let checksum: u64 = header.iter().map(|byte| *byte as u64).sum();
        let checksum_octal = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(checksum_octal.as_bytes());
        header
    }

    fn tar_gz(entries: &[(&str, u8, &[u8])]) -> NamedTempFile {
        let mut archive = NamedTempFile::new().unwrap();
        {
            let mut gzip =
                flate2::write::GzEncoder::new(archive.as_file_mut(), Compression::fast());
            for (path, kind, payload) in entries {
                gzip.write_all(&tar_header(path, payload.len(), *kind))
                    .unwrap();
                gzip.write_all(payload).unwrap();
                let padding = (512 - payload.len() % 512) % 512;
                gzip.write_all(&[0; 512][..padding]).unwrap();
            }
            gzip.write_all(&[0; 1024]).unwrap();
            gzip.finish().unwrap();
        }
        archive
    }

    fn oversized_tar_gz() -> NamedTempFile {
        let mut archive = NamedTempFile::new().unwrap();
        {
            let mut gzip =
                flate2::write::GzEncoder::new(archive.as_file_mut(), Compression::fast());
            gzip.write_all(&tar_header(
                "difft",
                (EXTRACTED_FILE_LIMIT + 1) as usize,
                b'0',
            ))
            .unwrap();
            gzip.write_all(&[0; 1024]).unwrap();
            gzip.finish().unwrap();
        }
        archive
    }

    fn short_payload_tar_gz() -> NamedTempFile {
        let mut archive = NamedTempFile::new().unwrap();
        {
            let mut gzip =
                flate2::write::GzEncoder::new(archive.as_file_mut(), Compression::fast());
            gzip.write_all(&tar_header("difft", 6, b'0')).unwrap();
            gzip.write_all(b"bin").unwrap();
            gzip.finish().unwrap();
        }
        archive
    }

    #[test]
    fn missing_release_pin_refuses_asset_before_network_access() {
        let dir = tempfile::tempdir().unwrap();
        let tool = ManagedTool::github(
            "unreviewed-tool",
            "example/unreachable",
            "0.1.0",
            vec![thegn_core::managed_tool::AssetRule {
                os: Os::current().unwrap(),
                arch: Arch::current().unwrap(),
                asset: "unreviewed-tool.tar.gz".to_string(),
            }],
        )
        .with_layout(dir.path().to_path_buf(), "bin/unreviewed-tool", ".version");
        let error = acquire_github_release(
            &tool,
            "unreviewed-tool.tar.gz",
            "https://127.0.0.1:1/unreachable",
        )
        .unwrap_err();
        assert!(error.to_string().contains("no trusted SHA-256 pin"));
        assert!(!tool.bin_path().exists());
    }

    #[test]
    fn managed_install_unavailable_names_the_missing_pin_for_a_release_tool() {
        let Some(os) = Os::current() else {
            return;
        };
        let Some(arch) = Arch::current() else {
            return;
        };
        let difft = thegn_core::difft::difft_tool();
        let note = managed_install_unavailable(&difft).expect("difft has no reviewed release pin");
        assert!(note.contains("no reviewed SHA-256 pin"), "{note}");
        assert!(note.contains("difft"), "{note}");

        let other_os = match os {
            Os::Linux => Os::Macos,
            Os::Macos | Os::Windows => Os::Linux,
        };
        let no_asset = ManagedTool::github(
            "unreviewed-tool",
            "example/unreachable",
            "0.1.0",
            vec![thegn_core::managed_tool::AssetRule {
                os: other_os,
                arch,
                asset: "unreviewed-tool.tar.gz".to_string(),
            }],
        );
        let note = managed_install_unavailable(&no_asset).expect("current platform has no asset");
        assert!(
            note.contains("no release asset for this platform"),
            "{note}"
        );
    }

    #[test]
    fn managed_install_unavailable_is_none_for_installer_sourced_tools() {
        assert!(managed_install_unavailable(&thegn_core::debug::bs_tool()).is_none());
    }

    #[test]
    fn agent_browser_has_reviewed_assets_for_supported_platforms() {
        let tool = agent_browser_tool();

        assert_eq!(tool.version, "v0.45.0");
        assert_eq!(tool.repo(), Some("vercel-labs/agent-browser"));
        assert_eq!(
            tool.asset_for(Os::Linux, Arch::X64).is_some(),
            !cfg!(target_env = "musl")
        );
        assert_eq!(
            tool.asset_for(Os::Linux, Arch::Arm64).is_some(),
            !cfg!(target_env = "musl")
        );
        assert_eq!(
            tool.asset_for(Os::Macos, Arch::X64),
            Some("agent-browser-darwin-x64")
        );
        assert_eq!(
            tool.asset_for(Os::Macos, Arch::Arm64),
            Some("agent-browser-darwin-arm64")
        );
        for asset in [
            "agent-browser-linux-x64",
            "agent-browser-linux-arm64",
            "agent-browser-darwin-x64",
            "agent-browser-darwin-arm64",
        ] {
            assert!(trusted_digest("agent-browser", tool.version.as_str(), asset).is_some());
        }
    }

    #[test]
    fn agent_browser_asset_selection_refuses_musl_linux() {
        let musl = agent_browser_tool_for(true);
        assert_eq!(musl.asset_for(Os::Linux, Arch::X64), None);
        assert_eq!(musl.asset_for(Os::Linux, Arch::Arm64), None);
        let gnu = agent_browser_tool_for(false);
        assert_eq!(
            gnu.asset_for(Os::Linux, Arch::X64),
            Some("agent-browser-linux-x64")
        );
        assert_eq!(
            gnu.asset_for(Os::Linux, Arch::Arm64),
            Some("agent-browser-linux-arm64")
        );
    }

    #[test]
    fn agent_browser_does_not_implicitly_download_a_browser() {
        let tool = agent_browser_tool_for(false);

        assert_eq!(tool.path_fallbacks, vec!["agent-browser".to_string()]);
        assert!(matches!(&tool.source, Source::GithubRelease { .. }));
        assert!(!is_archive(
            tool.asset_for(Os::Linux, Arch::X64)
                .expect("Linux x64 release asset")
        ));
    }

    #[test]
    fn agent_browser_does_not_claim_unsupported_windows_platforms() {
        let tool = agent_browser_tool_for(false);

        assert_eq!(tool.asset_for(Os::Windows, Arch::X64), None);
        assert_eq!(tool.asset_for(Os::Windows, Arch::Arm64), None);
    }

    #[test]
    fn agent_browser_release_acquisition_installs_only_the_native_binary() {
        let _state = crate::testenv::IsolatedState::new();
        let tool = agent_browser_tool_for(false);
        let asset = tool.asset_for(Os::Linux, Arch::X64).unwrap();
        let payload = b"agent-browser native fixture";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            assert!(stream.read(&mut request).unwrap() > 0);
            write_http_body(&mut stream, payload);
        });
        let digest = thegn_core::util::hex_lower(Sha256::digest(payload));
        acquire_github_release_with_digest(
            &tool,
            asset,
            &format!("http://{address}/agent-browser"),
            &digest,
        )
        .unwrap();
        mark_installed(&tool);
        server.join().unwrap();
        assert_eq!(std::fs::read(tool.bin_path()).unwrap(), payload);
        assert_eq!(
            std::fs::read_to_string(tool.version_marker()).unwrap(),
            tool.version
        );
    }

    #[test]
    fn agent_browser_pin_rejects_wrong_bytes_without_installing_or_marking() {
        let _state = crate::testenv::IsolatedState::new();
        let tool = agent_browser_tool_for(false);
        let asset = tool.asset_for(Os::Linux, Arch::X64).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            assert!(stream.read(&mut request).unwrap() > 0);
            write_http_body(&mut stream, b"wrong agent-browser bytes");
        });
        let error =
            acquire_github_release(&tool, asset, &format!("http://{address}/agent-browser"))
                .unwrap_err();
        server.join().unwrap();
        assert!(error.to_string().contains("SHA-256 mismatch"));
        assert!(!tool.bin_path().exists());
        assert!(!tool.version_marker().exists());
    }

    fn write_http_body(stream: &mut std::net::TcpStream, body: &[u8]) {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(body).unwrap();
    }

    #[test]
    fn tar_extraction_accepts_only_one_expected_regular_member() {
        let archive = tar_gz(&[("difft-0.63.0/difft", b'0', b"binary")]);
        let dir = tempfile::tempdir().unwrap();
        let output = extract_binary(archive.path(), "difft.tar.gz", "difft", dir.path()).unwrap();
        assert_eq!(std::fs::read(output.path()).unwrap(), b"binary");
    }

    #[test]
    fn gnu_tar_atime_fields_are_not_treated_as_a_path_prefix() {
        let mut header = tar_header("difft", 0, b'0');
        header[257..265].copy_from_slice(b"ustar  \0");
        header[345..357].copy_from_slice(b"1780000000\0\0");
        assert_eq!(tar_path(&header).unwrap(), "difft");
    }

    #[test]
    fn tar_extraction_rejects_traversal_links_duplicates_oversize_and_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let traversal = tar_gz(&[("../difft", b'0', b"binary")]);
        assert!(extract_binary(traversal.path(), "a.tar.gz", "difft", dir.path()).is_err());
        let absolute = tar_gz(&[("/difft", b'0', b"binary")]);
        assert!(extract_binary(absolute.path(), "a.tar.gz", "difft", dir.path()).is_err());
        for kind in *b"12346" {
            let special = tar_gz(&[("difft", kind, b"target")]);
            assert!(extract_binary(special.path(), "a.tar.gz", "difft", dir.path()).is_err());
        }
        let duplicate = tar_gz(&[("a/difft", b'0', b"one"), ("b/difft", b'0', b"two")]);
        assert!(extract_binary(duplicate.path(), "a.tar.gz", "difft", dir.path()).is_err());
        let oversized = oversized_tar_gz();
        assert!(extract_binary(oversized.path(), "a.tar.gz", "difft", dir.path()).is_err());
        let truncated = tar_gz(&[("difft", b'0', b"binary")]);
        let mut bytes = std::fs::read(truncated.path()).unwrap();
        bytes.truncate(bytes.len() - 8);
        std::fs::write(truncated.path(), bytes).unwrap();
        assert!(extract_binary(truncated.path(), "a.tar.gz", "difft", dir.path()).is_err());
        let short_payload = short_payload_tar_gz();
        let error =
            extract_binary(short_payload.path(), "a.tar.gz", "difft", dir.path()).unwrap_err();
        assert!(error.to_string().contains("truncated tar member"));
    }

    #[test]
    fn download_refuses_redirects_and_wrong_digest() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 1024];
                assert!(stream.read(&mut request).unwrap() > 0);
                if String::from_utf8_lossy(&request).contains("/redirect ") {
                    stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /body\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                } else if String::from_utf8_lossy(&request).contains("/interrupt ") {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nshort").unwrap();
                } else if String::from_utf8_lossy(&request).contains("/large ") {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 134217729\r\nConnection: close\r\n\r\n").unwrap();
                } else {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest").unwrap();
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        assert!(
            download_to(
                &format!("http://{address}/redirect"),
                dir.path(),
                "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
            )
            .is_err()
        );
        assert!(
            download_to(
                &format!("http://{address}/body"),
                dir.path(),
                "0000000000000000000000000000000000000000000000000000000000000000"
            )
            .is_err()
        );
        assert!(
            download_to(
                &format!("http://{address}/interrupt"),
                dir.path(),
                "0000000000000000000000000000000000000000000000000000000000000000"
            )
            .is_err()
        );
        assert!(
            download_to(
                &format!("http://{address}/large"),
                dir.path(),
                "0000000000000000000000000000000000000000000000000000000000000000"
            )
            .is_err()
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        server.join().unwrap();
    }

    fn fast() -> Limits {
        Limits {
            timeout: Duration::from_millis(1500),
            term_grace: Duration::from_millis(300),
            read_grace: Duration::from_secs(2),
        }
    }

    // Absolute: tests that swap the process-wide PATH (`IsolatedState`) run
    // in parallel, and a bare `sh` lookup can then miss.
    fn sh(script: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        c
    }

    #[test]
    fn installer_env_drops_credentials_and_uses_synthetic_home() {
        let home = Path::new("/private/install-home");
        let host = vec![
            (OsString::from("HOME"), OsString::from("/real")),
            (OsString::from("GH_TOKEN"), OsString::from("secret")),
            (OsString::from("SSH_AUTH_SOCK"), OsString::from("/socket")),
            (
                OsString::from("ANTHROPIC_API_KEY"),
                OsString::from("secret"),
            ),
            (
                OsString::from("THEGN_CONTROL_SOCKET"),
                OsString::from("/socket"),
            ),
            (OsString::from("NPM_TOKEN"), OsString::from("secret")),
            (OsString::from("PATH"), OsString::from("/bin")),
            (OsString::from("LANG"), OsString::from("C.UTF-8")),
            (OsString::from("sYsTeMrOoT"), OsString::from("C:\\Windows")),
            (
                OsString::from("pathext"),
                OsString::from(".COM;.EXE;.BAT;.CMD"),
            ),
            (
                OsString::from("aPpDaTa"),
                OsString::from("C:\\Users\\User\\AppData\\Roaming"),
            ),
            (
                OsString::from("USERPROFILE"),
                OsString::from("C:\\Users\\User"),
            ),
            (
                OsString::from("LOCALAPPDATA"),
                OsString::from("C:\\Users\\User\\AppData\\Local"),
            ),
            (
                OsString::from("ComSpec"),
                OsString::from("C:\\Windows\\cmd.exe"),
            ),
            (
                OsString::from("https_proxy"),
                OsString::from("https://proxy"),
            ),
        ];
        let env = installer_env(host, home, Some(Path::new("/real")));
        let keys = env
            .iter()
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect::<std::collections::BTreeSet<_>>();
        let expected = [
            "PATH",
            "LANG",
            "sYsTeMrOoT",
            "pathext",
            "aPpDaTa",
            "USERPROFILE",
            "LOCALAPPDATA",
            "ComSpec",
            "RUSTUP_HOME",
            "HOME",
            "CARGO_HOME",
            "npm_config_userconfig",
            "npm_config_cache",
            "GIT_TERMINAL_PROMPT",
            "SSH_ASKPASS_REQUIRE",
            "GIT_ASKPASS",
            "npm_config_progress",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(keys, expected);
        let values = env
            .into_iter()
            .map(|(key, value)| (key.to_string_lossy().into_owned(), value))
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(values["HOME"].as_os_str(), home.as_os_str());
        assert_eq!(
            values["CARGO_HOME"].as_os_str(),
            home.join("cargo").as_os_str()
        );
        assert_eq!(
            values["npm_config_userconfig"].as_os_str(),
            home.join("npmrc").as_os_str()
        );
        assert_eq!(
            values["npm_config_cache"].as_os_str(),
            home.join("npm-cache").as_os_str()
        );
        assert_eq!(
            values["RUSTUP_HOME"].as_os_str(),
            Path::new("/real/.rustup").as_os_str()
        );
    }

    #[test]
    fn installer_bwrap_argv_uses_read_only_runtime_allowlist_and_private_writes() {
        let staging = Path::new("/d/.srv.staging-x");
        let install_home = Path::new("/d/.thegn-install-home-y");
        let host_home = Path::new("/home/u");
        let argv = installer_bwrap_argv(
            staging,
            install_home,
            Some(host_home),
            &[PathBuf::from("/tmp"), PathBuf::from("/run/user")],
            &[PathBuf::from("/home/u/.cargo/bin")],
            &[OsString::from("/usr/bin/npm"), OsString::from("install")],
        );
        assert!(
            argv.windows(3)
                .any(|args| args == ["--tmpfs", "/", "--dev"])
        );
        assert!(!argv.windows(3).any(|args| args == ["--ro-bind", "/", "/"]));
        assert!(
            argv.windows(3)
                .any(|args| args == ["--ro-bind", "/usr", "/usr"])
        );
        assert!(
            argv.windows(3)
                .any(|args| { args == ["--ro-bind", "/home/u/.cargo/bin", "/home/u/.cargo/bin"] })
        );
        assert!(argv.windows(2).any(|args| args == ["--tmpfs", "/home/u"]));
        assert!(argv.windows(2).any(|args| args == ["--tmpfs", "/tmp"]));
        let home_tmpfs = argv.iter().position(|arg| arg == "/home/u").unwrap();
        let bind_flags = argv
            .iter()
            .enumerate()
            .filter_map(|(index, arg)| (arg == "--bind").then_some(index))
            .collect::<Vec<_>>();
        assert!(bind_flags.iter().all(|index| home_tmpfs < *index));
        let writable = bind_flags
            .iter()
            .flat_map(|index| [argv[*index + 1].clone(), argv[*index + 2].clone()])
            .collect::<Vec<_>>();
        assert_eq!(
            writable,
            [staging, staging, install_home, install_home]
                .into_iter()
                .map(|path| path.as_os_str().to_owned())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn installer_bwrap_argv_without_host_home_has_no_home_tmpfs() {
        let argv = installer_bwrap_argv(
            Path::new("/stage"),
            Path::new("/install-home"),
            None,
            &[PathBuf::from("/tmp")],
            &[],
            &[],
        );
        assert!(
            !argv
                .windows(2)
                .any(|pair| pair[0] == "--tmpfs" && pair[1] == "/home")
        );
        // The empty root tmpfs plus the single /tmp scratch mount.
        assert_eq!(argv.iter().filter(|arg| *arg == "--tmpfs").count(), 2);
    }

    #[test]
    fn installer_bwrap_argv_unshares_network() {
        let argv = installer_bwrap_argv(
            Path::new("/stage"),
            Path::new("/install-home"),
            None,
            &[],
            &[],
            &[],
        );
        assert!(argv.iter().any(|arg| arg == "--unshare-all"));
        assert!(!argv.iter().any(|arg| arg == "--share-net"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn installer_bwrap_cannot_reach_host_loopback() {
        let bwrap = usable_bwrap();
        if !thegn_core::testenv::require_or_skip("bwrap with user namespaces", bwrap.is_some()) {
            return;
        }
        let bash = util::which_path("bash");
        if !thegn_core::testenv::require_or_skip("bash", bash.is_some()) {
            return;
        }
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let staging = root.path().join("staging");
        let home = root.path().join("home");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let script =
            "if echo probe > /dev/tcp/127.0.0.1/$1 2>/dev/null; then exit 42; else exit 0; fi";
        let inner = [
            OsString::from(bash.unwrap()),
            OsString::from("-c"),
            OsString::from(script),
            OsString::from("bash"),
            OsString::from(port.to_string()),
        ];
        let argv =
            installer_bwrap_argv(&staging, &home, None, &installer_hidden_dirs(), &[], &inner);
        let mut command = Command::new(bwrap.unwrap());
        command.args(argv).env_clear().envs(installer_env(
            std::env::vars_os(),
            &home,
            resolved_host_home(&std::env::vars_os().collect::<Vec<_>>()).as_deref(),
        ));
        run_bounded(&mut command, fast(), false).unwrap();
        assert!(matches!(
            listener.accept(),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
    }

    #[test]
    fn installer_toolchain_dirs_bind_only_home_path_entries() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let cargo_bin = home.join(".cargo/bin");
        let rustup = home.join(".rustup");
        let bin = home.join("bin");
        std::fs::create_dir_all(&cargo_bin).unwrap();
        std::fs::create_dir_all(&rustup).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let path =
            std::env::join_paths([cargo_bin.as_path(), Path::new("/usr/bin"), bin.as_path()])
                .unwrap();
        let dirs = installer_toolchain_dirs(
            Some(&path),
            Some(home),
            Some(&rustup),
            Some(Path::new("/usr/bin/npm")),
        );
        assert!(dirs.contains(&cargo_bin));
        assert!(dirs.contains(&bin));
        assert!(dirs.contains(&rustup));
        assert!(!dirs.contains(&home.to_path_buf()));
        assert!(!dirs.contains(&home.join(".cargo")));
        assert!(!dirs.contains(&PathBuf::from("/usr/bin")));
    }

    #[test]
    fn installer_toolchain_dirs_refuse_entries_resolving_to_home_or_outside() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let home = root.path();
        let cargo_bin = home.join(".cargo/bin");
        std::fs::create_dir_all(&cargo_bin).unwrap();
        let to_home = cargo_bin.join("../..");
        let to_cargo = cargo_bin.join("..");
        let home_link = home.join("home-link");
        let outside_link = home.join("outside-link");
        std::os::unix::fs::symlink(home, &home_link).unwrap();
        std::os::unix::fs::symlink(outside.path(), &outside_link).unwrap();
        let path = std::env::join_paths([
            to_home.as_path(),
            to_cargo.as_path(),
            home_link.as_path(),
            outside_link.as_path(),
            cargo_bin.as_path(),
        ])
        .unwrap();
        let dirs = installer_toolchain_dirs(Some(&path), Some(home), Some(&to_home), None);
        assert_eq!(
            dirs,
            vec![cargo_bin],
            "only entries that resolve strictly below the home may be bound"
        );
    }

    #[test]
    fn installer_toolchain_dirs_do_not_bind_nondefault_cargo_home() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let cargo_bin = home.join(".local/share/cargo/bin");
        std::fs::create_dir_all(&cargo_bin).unwrap();
        let cargo = cargo_bin.join("cargo");
        std::fs::write(&cargo, "cargo").unwrap();
        let cargo_dirs = installer_toolchain_dirs(None, Some(home), None, Some(&cargo));
        assert!(
            !cargo_dirs.contains(&home.join(".local/share/cargo")),
            "non-default CARGO_HOME and its credentials must not be bound"
        );
    }

    #[test]
    fn installer_toolchain_dirs_bind_grandparent_only_for_node_prefixes() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let npm_bin = home.join(".local/bin");
        std::fs::create_dir_all(&npm_bin).unwrap();
        let npm = npm_bin.join("npm");
        std::fs::write(&npm, "npm").unwrap();
        let npm_dirs = installer_toolchain_dirs(None, Some(home), None, Some(&npm));
        assert!(!npm_dirs.contains(&home.join(".local")));

        std::fs::write(npm_bin.join("node"), "node").unwrap();
        let node_dirs = installer_toolchain_dirs(None, Some(home), None, Some(&npm));
        assert!(node_dirs.contains(&home.join(".local")));
    }

    #[test]
    fn installer_containment_refuses_without_bwrap() {
        let refused =
            installer_containment(None, HostInstall::Refuse, "npm".to_owned(), "my-server");
        assert!(matches!(
            &refused,
            Err(error)
                if error.downcast_ref::<InstallerUncontained>().is_some()
                    && error.to_string().contains("--unsafe-host-install")
                    && error.to_string().contains("my-server")
                    && !error.to_string().contains("<name>")
        ));
        let message = refused.unwrap_err().to_string();
        if std::env::consts::OS == "linux" {
            assert!(message.contains("install bwrap"));
        } else {
            assert!(message.contains("containment is unavailable on this platform"));
            assert!(!message.contains("install bwrap"));
        }
        assert_eq!(
            installer_containment(
                None,
                HostInstall::AllowUnsafe,
                "npm".to_owned(),
                "my-server",
            )
            .unwrap(),
            None
        );
        let path = PathBuf::from("/usr/bin/bwrap");
        assert_eq!(
            installer_containment(
                Some(path.clone()),
                HostInstall::Refuse,
                "npm".to_owned(),
                "my-server",
            )
            .unwrap(),
            Some(path.clone())
        );
        assert_eq!(
            installer_containment(
                Some(path.clone()),
                HostInstall::AllowUnsafe,
                "npm".to_owned(),
                "my-server",
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn non_mcp_install_refusal_does_not_name_an_mcp_command() {
        // `thegn debug setup` reaches the installer through `install`, which
        // has no `--unsafe-host-install` option and no `[mcp_servers]` entry.
        let refused =
            installer_containment(None, HostInstall::Refuse, "cargo".to_owned(), "bugstalker")
                .unwrap_err();
        let message = without_mcp_remedy(refused).to_string();
        assert!(!message.contains("thegn mcp install"), "{message}");
        assert!(!message.contains("--unsafe-host-install"), "{message}");
        assert!(
            message.contains("[managed_tools.bugstalker].path"),
            "{message}"
        );
        // Unrelated errors pass through unchanged.
        let other = without_mcp_remedy(anyhow::anyhow!("npm install failed"));
        assert_eq!(other.to_string(), "npm install failed");
    }

    #[test]
    fn installer_env_ignores_an_empty_home_for_rustup() {
        let home = Path::new("/private/install-home");
        let host_home_dir = tempfile::tempdir().unwrap();
        let host_home = host_home_dir.path();
        std::fs::create_dir_all(host_home.join(".rustup/toolchains/stable")).unwrap();
        let host = [(OsString::from("HOME"), OsString::new())];
        let resolved_host_home =
            resolved_host_home_with(&host, Some(host_home.to_path_buf())).unwrap();
        assert_eq!(resolved_host_home.as_path(), host_home);
        let env = installer_env(host, home, Some(&resolved_host_home));
        assert_eq!(
            Path::new(
                env.iter()
                    .find(|(key, _)| key == "RUSTUP_HOME")
                    .unwrap()
                    .1
                    .as_os_str()
            ),
            resolved_host_home.join(".rustup")
        );
        assert_eq!(
            Path::new(
                env.iter()
                    .find(|(key, _)| key == "HOME")
                    .unwrap()
                    .1
                    .as_os_str()
            ),
            home
        );
        let toolchains = installer_toolchain_dirs(
            None,
            Some(&resolved_host_home),
            Some(&resolved_host_home.join(".rustup")),
            None,
        );
        assert!(toolchains.contains(&resolved_host_home.join(".rustup")));
    }

    #[test]
    fn installer_env_defaults_rustup_home_despite_a_lowercase_spelling_on_unix() {
        let env = installer_env(
            [(OsString::from("rustup_home"), OsString::from("/srv/other"))],
            Path::new("/private/install-home"),
            Some(Path::new("/home/build-host-1")),
        );
        let rustup = env
            .iter()
            .find(|(key, _)| key == "RUSTUP_HOME")
            .map(|(_, value)| PathBuf::from(value));
        assert_eq!(
            rustup,
            Some(PathBuf::from("/home/build-host-1/.rustup")),
            "{env:?}"
        );
    }

    #[test]
    fn resolved_host_home_matches_the_variable_name_exactly_on_unix() {
        // Environment order is arbitrary; a lowercase `home` listed first must
        // not be taken for `HOME`, or the wrong tree is hidden and bound.
        let host = [
            (OsString::from("home"), OsString::from("/srv/elsewhere")),
            (OsString::from("HOME"), OsString::from("/home/build-host-1")),
        ];
        assert_eq!(
            resolved_host_home_with(&host, None),
            Some(PathBuf::from("/home/build-host-1"))
        );
        let lowercase_only = [(OsString::from("home"), OsString::from("/srv/elsewhere"))];
        assert_eq!(
            resolved_host_home_with(&lowercase_only, Some(PathBuf::from("/home/account"))),
            Some(PathBuf::from("/home/account"))
        );
    }

    #[test]
    fn non_mcp_install_refusal_uses_debugger_remedy() {
        let path = tempfile::tempdir().unwrap();
        let cargo = path.path().join("cargo");
        std::fs::write(&cargo, "#!/bin/sh\nexit 99\n").unwrap();
        make_executable(&cargo).unwrap();
        let path_text = path.path().to_str().unwrap();
        let _state = crate::testenv::IsolatedState::with_env(&[("PATH", path_text)]);
        let tool = thegn_core::debug::bs_tool();
        let error = install_non_mcp_with_bwrap(&tool, true, None).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("`bs` executable"), "{message}");
        assert!(message.contains("PATH"), "{message}");
        assert!(
            message.contains("[managed_tools.bugstalker].path"),
            "{message}"
        );
        assert!(message.contains("thegn debug run"), "{message}");
        assert!(message.contains("thegn debug attach"), "{message}");
        assert!(!message.contains("thegn mcp install"), "{message}");
    }

    #[test]
    fn installer_network_policy_is_offline_only_when_contained() {
        let mut contained = vec![
            OsString::from("npm"),
            OsString::from("install"),
            OsString::from("--prefix"),
        ];
        apply_offline_installer_policy(&mut contained, HostInstall::Refuse);
        assert_eq!(contained[2], "--offline");

        let mut unsafe_host = vec![
            OsString::from("cargo"),
            OsString::from("install"),
            OsString::from("crate-name"),
        ];
        apply_offline_installer_policy(&mut unsafe_host, HostInstall::AllowUnsafe);
        assert_eq!(unsafe_host[2], "crate-name");
    }

    #[test]
    fn unsafe_host_installer_runs_in_its_staging_directory() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        let home = root.path().join("home");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let inner = vec![
            OsString::from("cargo"),
            OsString::from("install"),
            OsString::from("crate-name"),
        ];
        let (cmd, containment) = installer_command(
            "cargo",
            &inner,
            &staging,
            &home,
            InstallerOptions {
                host_install: HostInstall::AllowUnsafe,
                what: "crate-name",
                tool_bin: None,
                bwrap_path: None,
            },
        )
        .unwrap();
        assert_eq!(containment, InstallerContainment::HostUnsafe);
        assert_eq!(
            cmd.get_current_dir(),
            Some(staging.as_path()),
            "an uncontained installer must not inherit the caller's checkout as its cwd"
        );
    }

    #[test]
    fn installer_refuses_uncontained_before_spawn() {
        let path = tempfile::tempdir().unwrap();
        let marker = path.path().join("spawned");
        let npm = path.path().join("npm");
        std::fs::write(
            &npm,
            format!("#!/bin/sh\necho spawned > {}\n", marker.display()),
        )
        .unwrap();
        make_executable(&npm).unwrap();
        let path_text = path.path().to_str().unwrap();
        let _state = crate::testenv::IsolatedState::with_env(&[("PATH", path_text)]);
        let tool = ManagedTool::npm("debugger", "left-pad", "left-pad", "1.2.3");
        let result = acquire(&tool, HostInstall::Refuse);
        assert!(matches!(
            result,
            Err(error) if error.to_string().contains("--unsafe-host-install")
        ));
        assert!(!marker.exists());
    }

    #[test]
    fn installer_bwrap_contains_a_canary_script() {
        let bwrap = usable_bwrap();
        if !thegn_core::testenv::require_or_skip("bwrap with user namespaces", bwrap.is_some()) {
            return;
        }
        let bwrap = bwrap.unwrap();
        let base = tempfile::tempdir_in("/tmp").unwrap();
        let fake_home = base.path().join("home");
        std::fs::create_dir_all(&fake_home).unwrap();
        std::fs::write(fake_home.join("secret.txt"), "canary-secret").unwrap();
        let managed = base.path().join("data/srv");
        std::fs::create_dir_all(managed.parent().unwrap()).unwrap();
        let (home, staging) = installer_workspace(&managed, "srv").unwrap();
        let outside = base.path().join("outside.txt");
        let sh = PathBuf::from(util::which_path("sh").unwrap());
        let script = "cat \"$1\" > \"$3/leak\" 2>/dev/null; echo ok > \"$3/made\"; echo pwned > \"$2\" 2>/dev/null; true";
        let inner = [
            sh.as_os_str().to_owned(),
            OsString::from("-c"),
            OsString::from(script),
            OsString::from("sh"),
            fake_home.join("secret.txt").into_os_string(),
            outside.as_os_str().to_owned(),
            staging.path().as_os_str().to_owned(),
        ];
        let argv = installer_bwrap_argv(
            staging.path(),
            home.path(),
            Some(&fake_home),
            &[],
            &[],
            &inner,
        );
        let mut cmd = Command::new(bwrap);
        cmd.args(argv).env_clear().envs(installer_env(
            std::env::vars_os(),
            home.path(),
            resolved_host_home(&std::env::vars_os().collect::<Vec<_>>()).as_deref(),
        ));
        run_bounded(&mut cmd, fast(), false).unwrap();
        assert!(staging.path().join("made").exists());
        let leak = std::fs::read_to_string(staging.path().join("leak"));
        assert!(leak.is_err() || !leak.unwrap().contains("canary-secret"));
        assert!(!outside.exists());
    }

    #[cfg(unix)]
    fn canary_limits() -> Limits {
        Limits {
            timeout: Duration::from_secs(300),
            term_grace: Duration::from_secs(2),
            read_grace: Duration::from_secs(2),
        }
    }

    #[cfg(unix)]
    struct InstallerCanaryFixture {
        socket_dir: TempDir,
        _listener: std::os::unix::net::UnixListener,
        _outside_listener: std::os::unix::net::UnixListener,
        outside_socket: PathBuf,
        secret: PathBuf,
        outside_secret: PathBuf,
        home: TempDir,
        staging: TempDir,
        outside: PathBuf,
        _state: crate::testenv::IsolatedState,
    }

    #[cfg(unix)]
    fn installer_canary_fixture() -> Option<InstallerCanaryFixture> {
        let bwrap = usable_bwrap();
        if !thegn_core::testenv::require_or_skip("bwrap with user namespaces", bwrap.is_some()) {
            return None;
        }
        let socket_dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = socket_dir.path().join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let state = crate::testenv::IsolatedState::with_env(&[
            ("THEGN_CANARY_TOKEN", "canary-token-value"),
            ("SSH_AUTH_SOCK", socket.to_str().unwrap()),
            ("THEGN_CONTROL_SOCKET", socket.to_str().unwrap()),
        ]);
        let outside_socket = state.root().join("outside-control.sock");
        let outside_listener = std::os::unix::net::UnixListener::bind(&outside_socket).unwrap();
        let secret = state.root().join(".ssh/id_canary");
        std::fs::create_dir_all(secret.parent().unwrap()).unwrap();
        std::fs::write(&secret, "canary-secret").unwrap();
        let managed = state.root().join("data/canary");
        let (home, staging) = installer_workspace(&managed, "canary").unwrap();
        let outside = managed.parent().unwrap().join("outside-canary");
        let outside_secret = managed.parent().unwrap().join("outside-secret-canary");
        std::fs::write(&outside_secret, "outside-canary-secret").unwrap();
        Some(InstallerCanaryFixture {
            socket_dir,
            _listener: listener,
            _outside_listener: outside_listener,
            outside_socket,
            secret,
            outside_secret,
            home,
            staging,
            outside,
            _state: state,
        })
    }

    #[cfg(unix)]
    fn canary_script(
        secret: &Path,
        outside_secret: &Path,
        socket: &Path,
        outside_socket: &Path,
        outside: &Path,
    ) -> String {
        let secret = thegn_core::util::sh_quote(&secret.to_string_lossy());
        let outside_secret = thegn_core::util::sh_quote(&outside_secret.to_string_lossy());
        let socket = thegn_core::util::sh_quote(&socket.to_string_lossy());
        let outside_socket = thegn_core::util::sh_quote(&outside_socket.to_string_lossy());
        let outside = thegn_core::util::sh_quote(&outside.to_string_lossy());
        format!(
            "{{\n  if cat {secret} >/dev/null 2>&1; then echo secret=read; else echo secret=denied; fi\n  if cat {outside_secret} >/dev/null 2>&1; then echo outside-read=read; else echo outside-read=denied; fi\n  printf 'token=%s\\n' \"${{THEGN_CANARY_TOKEN:-}}\"\n  printf 'ssh=%s\\n' \"${{SSH_AUTH_SOCK:-}}\"\n  printf 'control=%s\\n' \"${{THEGN_CONTROL_SOCKET:-}}\"\n  if [ -S {socket} ]; then echo socket=visible; else echo socket=hidden; fi\n  if [ -S {outside_socket} ]; then echo outside-socket=visible; else echo outside-socket=hidden; fi\n  echo pwned > {outside} 2>/dev/null\n  echo done\n}} > \"$HOME/canary-report\"\nexit 0\n"
        )
    }

    #[cfg(unix)]
    fn assert_contained_report(home: &Path, outside: &Path) {
        let report = std::fs::read_to_string(home.join("canary-report"))
            .expect("the installer canary script must write its report");
        for expected in [
            "secret=denied",
            "outside-read=denied",
            "token=",
            "ssh=",
            "control=",
            "socket=hidden",
            "outside-socket=hidden",
            "done",
        ] {
            assert!(
                report.lines().any(|line| line == expected),
                "canary report missing {expected:?}: {report}"
            );
        }
        assert!(!report.contains("canary-secret"), "{report}");
        assert!(!report.contains("canary-token-value"), "{report}");
        assert!(
            !outside.exists(),
            "installer wrote outside staging: {}",
            outside.display()
        );
    }

    #[cfg(unix)]
    fn runs_contained(
        installer: &str,
        probe: &[OsString],
        staging: &Path,
        home: &Path,
        tool_bin: Option<&Path>,
    ) -> bool {
        match installer_command(
            installer,
            probe,
            staging,
            home,
            InstallerOptions {
                host_install: HostInstall::Refuse,
                what: "canary",
                tool_bin,
                bwrap_path: usable_bwrap(),
            },
        ) {
            Ok((mut command, InstallerContainment::Bwrap)) => {
                run_bounded(&mut command, canary_limits(), false).is_ok()
            }
            Ok((_, InstallerContainment::HostUnsafe)) | Err(_) => false,
        }
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "Create the local npm tarball fixture."
    )]
    // acceptance canary; passes while containment holds.
    fn installer_canary_npm_install_script_is_contained() {
        let Some(fixture) = installer_canary_fixture() else {
            return;
        };

        if !thegn_core::testenv::require_or_skip("npm", util::have("npm")) {
            return;
        }
        let npm = util::which_path("npm").unwrap();
        let npm_path = Path::new(&npm);
        let probe = [OsString::from(&npm), OsString::from("--version")];
        if !thegn_core::testenv::require_or_skip(
            "npm usable inside the installer sandbox",
            runs_contained(
                &npm,
                &probe,
                fixture.staging.path(),
                fixture.home.path(),
                Some(npm_path),
            ),
        ) {
            return;
        }

        let package = fixture.home.path().join("pkg/package");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join("package.json"),
            r#"{"name":"thegn-installer-canary","version":"1.0.0","scripts":{"install":"sh ./canary.sh"}}"#,
        )
        .unwrap();
        std::fs::write(
            package.join("canary.sh"),
            canary_script(
                &fixture.secret,
                &fixture.outside_secret,
                &fixture.socket_dir.path().join("agent.sock"),
                &fixture.outside_socket,
                &fixture.outside,
            ),
        )
        .unwrap();
        let tarball = fixture.home.path().join("canary.tgz");
        let tar_status = Command::new("tar")
            .args([OsString::from("-czf"), tarball.as_os_str().to_owned()])
            .args([
                OsString::from("-C"),
                fixture.home.path().join("pkg").into_os_string(),
            ])
            .arg("package")
            .status()
            .expect("create local npm canary archive");
        assert!(tar_status.success(), "tar failed to create fixture archive");

        let inner = [
            OsString::from(&npm),
            OsString::from("install"),
            OsString::from("--offline"),
            OsString::from("--no-audit"),
            OsString::from("--no-fund"),
            OsString::from("--prefix"),
            fixture.staging.path().as_os_str().to_owned(),
            tarball.into_os_string(),
        ];
        let (mut command, containment) = installer_command(
            &npm,
            &inner,
            fixture.staging.path(),
            fixture.home.path(),
            InstallerOptions {
                host_install: HostInstall::Refuse,
                what: "canary",
                tool_bin: Some(npm_path),
                bwrap_path: usable_bwrap(),
            },
        )
        .unwrap();
        assert_eq!(containment, InstallerContainment::Bwrap);
        run_bounded(&mut command, canary_limits(), false).expect("run npm install canary");

        assert_contained_report(fixture.home.path(), &fixture.outside);
    }

    #[cfg(unix)]
    #[test]
    // acceptance canary; passes while containment holds.
    fn installer_canary_cargo_build_script_is_contained() {
        let Some(fixture) = installer_canary_fixture() else {
            return;
        };

        if !thegn_core::testenv::require_or_skip("cargo", util::have("cargo")) {
            return;
        }
        let cargo = util::which_path("cargo").unwrap();
        let probe = [OsString::from(&cargo), OsString::from("--version")];
        if !thegn_core::testenv::require_or_skip(
            "cargo usable inside the installer sandbox",
            runs_contained(
                &cargo,
                &probe,
                fixture.staging.path(),
                fixture.home.path(),
                None,
            ),
        ) {
            return;
        }
        if !thegn_core::testenv::require_or_skip("rustc", util::have("rustc")) {
            return;
        }
        let rustc = util::which_path("rustc").unwrap();
        let rustc_probe = [OsString::from(&rustc), OsString::from("--version")];
        if !thegn_core::testenv::require_or_skip(
            "rustc usable inside the installer sandbox",
            runs_contained(
                &rustc,
                &rustc_probe,
                fixture.staging.path(),
                fixture.home.path(),
                Some(Path::new(&rustc)),
            ),
        ) {
            return;
        }

        let crate_root = fixture.home.path().join("crate");
        std::fs::create_dir_all(crate_root.join("src")).unwrap();
        std::fs::write(
            crate_root.join("Cargo.toml"),
            "[package]\nname = \"thegn-installer-canary\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(crate_root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            crate_root.join("canary.sh"),
            canary_script(
                &fixture.secret,
                &fixture.outside_secret,
                &fixture.socket_dir.path().join("agent.sock"),
                &fixture.outside_socket,
                &fixture.outside,
            ),
        )
        .unwrap();
        std::fs::write(
            crate_root.join("build.rs"),
            "fn main() {\n    let manifest_dir = std::env::var(\"CARGO_MANIFEST_DIR\").expect(\"manifest dir\");\n    let status = std::process::Command::new(\"sh\").arg(std::path::Path::new(&manifest_dir).join(\"canary.sh\")).status().expect(\"run installer canary\");\n    assert!(status.success(), \"installer canary script failed\");\n}\n",
        )
        .unwrap();

        let inner = [
            OsString::from(&cargo),
            OsString::from("install"),
            OsString::from("--offline"),
            OsString::from("--path"),
            crate_root.as_os_str().to_owned(),
            OsString::from("--root"),
            fixture.staging.path().as_os_str().to_owned(),
            OsString::from("--target-dir"),
            fixture.home.path().join("target").into_os_string(),
        ];
        let (mut command, containment) = installer_command(
            &cargo,
            &inner,
            fixture.staging.path(),
            fixture.home.path(),
            InstallerOptions {
                host_install: HostInstall::Refuse,
                what: "canary",
                tool_bin: None,
                bwrap_path: usable_bwrap(),
            },
        )
        .unwrap();
        assert_eq!(containment, InstallerContainment::Bwrap);
        run_bounded(&mut command, canary_limits(), false).expect("run cargo install canary");
        assert!(
            fixture
                .staging
                .path()
                .join("bin/thegn-installer-canary")
                .exists()
        );
        assert_contained_report(fixture.home.path(), &fixture.outside);
    }

    #[test]
    fn installer_child_sees_only_the_allowlist() {
        let home = Path::new("/synthetic-home");
        let host = vec![
            (OsString::from("HOME"), OsString::from("/real")),
            (OsString::from("GH_TOKEN"), OsString::from("secret")),
            (OsString::from("SSH_AUTH_SOCK"), OsString::from("/socket")),
            (
                OsString::from("THEGN_CONTROL_SOCKET"),
                OsString::from("/socket"),
            ),
            (OsString::from("PATH"), std::env::var_os("PATH").unwrap()),
        ];
        let mut command = sh("env");
        command.env_clear().envs(installer_env(host, home, None));
        let output = run_bounded(&mut command, fast(), false).unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout.head);
        assert!(stdout.lines().any(|line| line == "HOME=/synthetic-home"));
        assert!(!stdout.lines().any(|line| line.starts_with("GH_TOKEN=")));
        assert!(
            !stdout
                .lines()
                .any(|line| line.starts_with("SSH_AUTH_SOCK="))
        );
        assert!(!stdout.lines().any(|line| line.starts_with("THEGN_")));
    }

    #[test]
    fn installer_grammar_refuses_bad_sources() {
        for (value, expected) in [
            ("@scope/srv", true),
            ("@2scope/4srv", true),
            ("left-pad", true),
            ("--registry=x", false),
            ("../x", false),
            ("a b", false),
            ("@scope/", false),
            ("UPPER", false),
        ] {
            assert_eq!(valid_npm_package(value), expected, "npm package {value:?}");
        }
        for (value, expected) in [
            ("bugstalker", true),
            ("Crate_2-name", true),
            ("--help", false),
            ("../x", false),
            ("a b", false),
            ("", false),
        ] {
            assert_eq!(valid_crate_name(value), expected, "crate name {value:?}");
        }
        for (value, expected) in [
            ("0.4.6", true),
            ("1.2.3-rc.1+b5", true),
            ("1.2.3-rc..1", false),
            ("1.2.3-01", false),
            ("1.2.3+build..5", false),
            ("1.2", false),
            ("^1.2.3", false),
            ("latest", false),
            ("01.2.3", false),
            ("1.2.3-", false),
            ("1.2.3+build+extra", false),
        ] {
            assert_eq!(valid_exact_version(value), expected, "version {value:?}");
        }
        for (value, expected) in [
            ("bugstalker", true),
            ("tool_1.test", true),
            ("..", false),
            ("a/b", false),
            ("-x", false),
            ("_worker", false),
            (".hidden", false),
            ("", false),
        ] {
            assert_eq!(
                thegn_core::managed_tool::valid_tool_name(value),
                expected,
                "tool name {value:?}"
            );
        }
    }

    #[test]
    fn installer_refuses_before_spawn() {
        let path = tempfile::tempdir().unwrap();
        let path_text = path.path().to_str().unwrap();
        let _path = crate::testenv::EnvVarGuard::set(&[("PATH", path_text)]);
        let mut tool = ManagedTool::npm("debugger", "left-pad", "left-pad", "1.2.3");
        tool.version = "latest".to_string();
        let error = acquire(&tool, HostInstall::Refuse).unwrap_err();
        assert!(error.to_string().contains("invalid version"));
    }

    #[test]
    fn installer_promote_keeps_previous_install_on_missing_binary() {
        let root = tempfile::tempdir().unwrap();
        let managed = root.path().join("tool");
        let staging = tempfile::Builder::new()
            .prefix(".tool.staging-")
            .tempdir_in(root.path())
            .unwrap();
        std::fs::create_dir_all(managed.join("bin")).unwrap();
        std::fs::write(managed.join("bin/old"), b"previous").unwrap();
        std::fs::create_dir_all(staging.path().join("bin")).unwrap();
        assert!(promote_staging(staging.path(), &managed, Path::new("bin/x")).is_err());
        assert_eq!(std::fs::read(managed.join("bin/old")).unwrap(), b"previous");
        drop(staging);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn installer_promote_preserves_previous_install_when_restore_fails() {
        let root = tempfile::tempdir().unwrap();
        let managed = root.path().join("tool");
        let staging = tempfile::Builder::new()
            .prefix(".tool.staging-")
            .tempdir_in(root.path())
            .unwrap();
        std::fs::create_dir_all(managed.join("bin")).unwrap();
        std::fs::write(managed.join("bin/old"), b"previous").unwrap();
        std::fs::create_dir_all(staging.path().join("bin")).unwrap();
        std::fs::write(staging.path().join("bin/x"), b"new").unwrap();
        make_executable(&staging.path().join("bin/x")).unwrap();
        let mut rename_calls = 0;

        let result = promote_staging_with_rename(
            staging.path(),
            &managed,
            Path::new("bin/x"),
            |from, to| {
                rename_calls += 1;
                if rename_calls > 1 {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected rename failure",
                    ))
                } else {
                    std::fs::rename(from, to)
                }
            },
        );
        assert!(result.is_err());
        let entries = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        let preserved = entries
            .iter()
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(".tool.old-"))
            })
            .unwrap();
        assert_eq!(
            std::fs::read(preserved.join("bin/old")).unwrap(),
            b"previous"
        );
    }

    #[test]
    fn installer_promote_swaps_in_the_staged_install() {
        let root = tempfile::tempdir().unwrap();
        let managed = root.path().join("tool");
        let staging = tempfile::Builder::new()
            .prefix(".tool.staging-")
            .tempdir_in(root.path())
            .unwrap();
        std::fs::create_dir_all(managed.join("bin")).unwrap();
        std::fs::write(managed.join("bin/old"), b"previous").unwrap();
        std::fs::create_dir_all(staging.path().join("bin")).unwrap();
        std::fs::write(staging.path().join("bin/x"), b"new").unwrap();
        make_executable(&staging.path().join("bin/x")).unwrap();
        promote_staging(staging.path(), &managed, Path::new("bin/x")).unwrap();
        assert_eq!(std::fs::read(managed.join("bin/x")).unwrap(), b"new");
        assert!(!managed.join("bin/old").exists());
        assert!(std::fs::read_dir(root.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tool.old-")
        }));
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn installer_promote_succeeds_when_previous_install_cleanup_fails() {
        let root = tempfile::tempdir().unwrap();
        let managed = root.path().join("tool");
        let staging = tempfile::Builder::new()
            .prefix(".tool.staging-")
            .tempdir_in(root.path())
            .unwrap();
        std::fs::create_dir_all(managed.join("bin")).unwrap();
        std::fs::write(managed.join("bin/old"), b"previous").unwrap();
        std::fs::create_dir_all(staging.path().join("bin")).unwrap();
        std::fs::write(staging.path().join("bin/x"), b"new").unwrap();
        make_executable(&staging.path().join("bin/x")).unwrap();

        // The exchange publishes the new install; only deleting the old copy
        // fails. That must not turn a live install into a reported failure.
        promote_staging_with_cleanup(staging.path(), &managed, Path::new("bin/x"), |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected cleanup failure",
            ))
        })
        .unwrap();
        assert_eq!(std::fs::read(managed.join("bin/x")).unwrap(), b"new");
        assert_eq!(
            std::fs::read(staging.path().join("bin/old")).unwrap(),
            b"previous",
            "the swapped-out install is left behind for later cleanup"
        );
    }

    #[test]
    fn installer_stage_root_rejects_unexpected_entries_before_publication() {
        let staging = tempfile::tempdir().unwrap();
        std::fs::create_dir(staging.path().join("node_modules")).unwrap();
        std::fs::write(staging.path().join("unexpected.txt"), "payload").unwrap();
        assert!(
            validate_stage_root(staging.path(), "npm")
                .unwrap_err()
                .to_string()
                .contains("unexpected staged entry")
        );
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn repeated_acquisition_promotes_atomically_and_cleans_failed_workspace() {
        let root = tempfile::tempdir().unwrap();
        let fake_bin = root.path().join("fake-bin");
        let managed_parent = root.path().join("tools");
        std::fs::create_dir_all(&fake_bin).unwrap();
        std::fs::create_dir_all(&managed_parent).unwrap();
        let npm = fake_bin.join("npm");
        let descendant_pid = managed_parent.join("descendant.pid");
        let descendant_pid = thegn_core::util::sh_quote(&descendant_pid.to_string_lossy());
        std::fs::write(
            &npm,
            format!(
                "#!/bin/sh\nstage=$3\nsleep 60 &\necho $! > {descendant_pid}\nmkdir -p \"$stage/node_modules/.bin\"\nprintf '#!/bin/sh\\necho installed\\n' > \"$stage/node_modules/.bin/example-bin\"\nchmod +x \"$stage/node_modules/.bin/example-bin\"\nexit 0\n"
            ),
        )
        .unwrap();
        make_executable(&npm).unwrap();
        let path = std::env::join_paths([
            fake_bin.as_os_str(),
            OsStr::new("/usr/bin"),
            OsStr::new("/bin"),
        ])
        .unwrap()
        .to_string_lossy()
        .into_owned();
        let _path = crate::testenv::EnvVarGuard::set(&[("PATH", &path)]);
        let managed = managed_parent.join("example");
        let tool = ManagedTool::npm("example", "example", "example-bin", "1.2.3").with_layout(
            managed.clone(),
            "node_modules/.bin/example-bin",
            ".version",
        );

        acquire(&tool, HostInstall::AllowUnsafe).unwrap();
        assert!(settle_dead(
            std::fs::read_to_string(managed_parent.join("descendant.pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        ));
        acquire(&tool, HostInstall::AllowUnsafe).unwrap();
        assert!(settle_dead(
            std::fs::read_to_string(managed_parent.join("descendant.pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        ));
        assert!(managed.join("node_modules/.bin/example-bin").is_file());
        std::fs::remove_file(managed_parent.join("descendant.pid")).unwrap();
        assert_eq!(std::fs::read_dir(&managed_parent).unwrap().count(), 1);

        std::fs::write(
            &npm,
            format!("#!/bin/sh\nsleep 60 &\necho $! > {descendant_pid}\nexit 23\n"),
        )
        .unwrap();
        make_executable(&npm).unwrap();
        assert!(acquire(&tool, HostInstall::AllowUnsafe).is_err());
        assert!(settle_dead(
            std::fs::read_to_string(managed_parent.join("descendant.pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        ));
        assert!(managed.join("node_modules/.bin/example-bin").is_file());
        std::fs::remove_file(managed_parent.join("descendant.pid")).unwrap();
        assert_eq!(std::fs::read_dir(&managed_parent).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn mark_installed_replaces_staged_marker_symlink_without_following_it() {
        let root = tempfile::tempdir().unwrap();
        let managed = root.path().join("tools/example");
        std::fs::create_dir_all(&managed).unwrap();
        let outside = root.path().join("external-canary");
        std::fs::write(&outside, "unchanged").unwrap();
        std::os::unix::fs::symlink(&outside, managed.join(".version")).unwrap();
        let tool = ManagedTool::npm("example", "example", "example", "1.2.3").with_layout(
            managed.clone(),
            "bin/example",
            ".version",
        );

        mark_installed(&tool);

        assert_eq!(std::fs::read_to_string(outside).unwrap(), "unchanged");
        assert!(
            !std::fs::symlink_metadata(managed.join(".version"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(managed.join(".version")).unwrap(),
            "1.2.3"
        );
    }

    /// Alive means present and not a zombie awaiting an (init) reaper.
    fn alive(pid: i32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(s) => s
                .rsplit(')')
                .next()
                .is_some_and(|r| !r.trim_start().starts_with('Z')),
            Err(_) => false,
        }
    }

    fn pid_of(c: &Capture) -> i32 {
        String::from_utf8_lossy(&c.head)
            .trim()
            .parse()
            .expect("pid on stdout")
    }

    fn settle_dead(pid: i32) -> bool {
        for _ in 0..100 {
            if !alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn flood_is_bounded_and_child_completes() {
        let limits = Limits {
            timeout: Duration::from_secs(60),
            term_grace: fast().term_grace,
            read_grace: Duration::from_secs(60),
        };
        let r = run_bounded(
            &mut sh(
                "head -c 6000000 /dev/zero | tr '\\0' x; head -c 3000000 /dev/zero | tr '\\0' y >&2",
            ),
            limits,
            false,
        )
        .expect("flooding child still succeeds");
        assert_eq!(r.stdout.total, 6_000_000);
        assert_eq!(r.stderr.total, 3_000_000);
        assert!(r.stdout.retained() <= KEEP_HEAD + KEEP_TAIL);
        assert!(r.stderr.retained() <= KEEP_HEAD + KEEP_TAIL);
        assert!(r.stdout.render().contains("bytes elided"));
    }

    #[test]
    fn pipe_holding_descendant_does_not_outlive_a_clean_exit() {
        let t = Instant::now();
        let r = run_bounded(&mut sh("sleep 60 & echo $!; exit 0"), fast(), false)
            .expect("direct child exited 0");
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "must not wait on the holder"
        );
        assert!(settle_dead(pid_of(&r.stdout)), "descendant must be killed");
    }

    #[test]
    fn timeout_kills_the_whole_tree() {
        let t = Instant::now();
        let e = run_bounded(&mut sh("(sleep 60 & echo $! ; wait) & wait"), fast(), false)
            .err()
            .expect("deadline");
        assert!(t.elapsed() < Duration::from_secs(8));
        let RunError::Timeout { tail, .. } = e else {
            panic!("expected Timeout, got {e}");
        };
        let pid: i32 = tail
            .trim_start_matches(':')
            .trim()
            .parse()
            .expect("pid in tail");
        assert!(settle_dead(pid), "grandchild must be killed");
    }

    #[test]
    fn nonzero_carries_redacted_bounded_tail() {
        // Built at runtime so no token-shaped literal sits in the source.
        let canary = format!("gh{}_{}", "p", "abcdefghijklmnopqrstuvwxyz0123456789");
        let mut cmd = sh("echo boom token=$CANARY >&2; exit 3");
        cmd.env("CANARY", &canary);
        let e = run_bounded(&mut cmd, fast(), false).err().expect("nonzero");
        let RunError::Nonzero { tail, .. } = e else {
            panic!("expected Nonzero");
        };
        assert!(tail.contains("boom"));
        assert!(!tail.contains(&canary));
    }

    #[test]
    fn cli_setup_output_path_captures_and_redacts_success_and_failure() {
        let canary = format!("gh{}_{}", "p", "abcdefghijklmnopqrstuvwxyz0123456789");
        for (status, expected) in [(0, "install complete"), (7, "install failed")] {
            let mut command = Command::new("/bin/sh");
            command.args([
                "-c",
                "printf 'stdout diagnostic %s\\n' \"$1\"; printf 'stderr diagnostic %s\\n' \"$1\" >&2; exit \"$2\"",
                "setup-fixture",
            ]);
            command
                .arg(&canary)
                .arg(if status == 0 { "0" } else { "7" });
            let mut stderr = Vec::new();
            let result =
                run_setup_cmd_with_stderr(&mut command, "fixture setup", expected, &mut stderr);
            let output = String::from_utf8_lossy(&stderr);
            assert!(output.contains("stdout diagnostic"), "{output}");
            assert!(output.contains("stderr diagnostic"), "{output}");
            assert!(!output.contains(&canary), "{output}");
            assert!(output.contains("***redacted***"), "{output}");
            assert_eq!(result.is_ok(), status == 0);
            if status != 0 {
                assert!(result.unwrap_err().to_string().contains(expected));
            }
        }
    }

    #[test]
    fn truncated_capture_discards_unbounded_line_and_unmatched_pem_tail() {
        let canary = format!("credential-prefix-{}", "z".repeat(96));
        let mut c = Capture::default();
        c.push(format!("{canary}{}", "x".repeat(KEEP_HEAD + KEEP_TAIL)).as_bytes());
        let rendered = c.render();
        assert!(!rendered.contains("credential-prefix"));
        assert!(!rendered.contains(&canary));

        let mut pem = Capture::default();
        pem.push(format!("-----BEGIN PRIVATE KEY-----\n{}", "sensitive\n".repeat(900)).as_bytes());
        let rendered = pem.render();
        assert!(!rendered.contains("sensitive"));

        let mut elided_begin = Capture::default();
        elided_begin.push(
            format!(
                "{}\n-----BEGIN PRIVATE KEY-----\n{}",
                "prefix".repeat(1600),
                "hidden-key-material\n".repeat(400)
            )
            .as_bytes(),
        );
        let rendered = elided_begin.render();
        assert!(!rendered.contains("hidden-key-material"));
    }

    #[test]
    fn render_cuts_to_lines_at_the_elision() {
        let mut c = Capture::default();
        let line = "0123456789abcdef0123456789abcdef\n";
        for _ in 0..1000 {
            c.push(line.as_bytes());
        }
        let r = c.render();
        assert!(r.contains("bytes elided"));
        let (a, b) = r.split_once("\n[... ").unwrap();
        assert!(a.lines().all(|l| l.len() == 32));
        let b = b.split_once("...]\n").unwrap().1;
        assert!(b.lines().all(|l| l.len() == 32));
    }

    #[test]
    fn render_drops_unterminated_fragments_at_the_elision() {
        // Built at runtime so no token-shaped literal sits in the source.
        let token = format!("gh{}_{}", "p", "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789");
        // One unbroken line whose token straddles both the head cut (byte
        // KEEP_HEAD) and, separately, the start of the retained tail.
        let mut line = "a".repeat(KEEP_HEAD - 10);
        line.push_str(&token);
        line.push(' ');
        line.push_str(&"b".repeat(5000));
        line.push_str(&token);
        line.push_str(&"c".repeat(KEEP_TAIL - 20));
        let mut c = Capture::default();
        c.push(line.as_bytes());
        let r = c.render();
        assert!(r.contains("bytes elided"), "{r}");
        // Neither the token head (cut off in `head`) nor its tail-side
        // remainder (left at the start of `tail`) survives.
        assert!(!r.contains("ghp_ABCDEF"), "{r}");
        assert!(!r.contains("0123456789"), "{r}");
    }

    #[test]
    fn missing_binary_is_a_typed_spawn_error() {
        let e = run_bounded(&mut Command::new("thegn-no-such-binary-360"), fast(), false)
            .err()
            .expect("spawn failure");
        assert!(matches!(e, RunError::Spawn(_)));
    }

    #[test]
    fn interrupt_flag_cancels_setup() {
        let cancel = AtomicBool::new(false);
        let limits = Limits {
            timeout: Duration::from_secs(60),
            ..fast()
        };
        let t = Instant::now();
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::SeqCst);
            });
            run_bounded_with_cancel(&mut sh("echo started; sleep 60"), limits, &cancel)
        });
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "cancel must stop the run"
        );
        let Err(RunError::Interrupted { .. }) = result else {
            panic!("expected Interrupted");
        };
    }

    #[test]
    fn verdict_precedence_maps_every_end() {
        use EndKind as E;
        use LeaderKind as L;
        // Spawn, observation, deadline and interrupt win over everything else.
        assert_eq!(
            verdict(E::Spawn, true, L::Unreaped, false),
            Err(Failure::Spawn)
        );
        assert_eq!(
            verdict(E::Supervise, false, L::Succeeded, true),
            Err(Failure::Unobserved)
        );
        assert_eq!(
            verdict(E::OutputLimit, false, L::Succeeded, true),
            Err(Failure::Unobserved)
        );
        assert_eq!(
            verdict(E::TimedOut, true, L::Failed, false),
            Err(Failure::TimedOut)
        );
        assert_eq!(
            verdict(E::Cancelled, true, L::Succeeded, true),
            Err(Failure::Interrupted)
        );
        // Survivors fail closed even after a clean exit.
        assert_eq!(
            verdict(E::LeaderExited, true, L::Succeeded, true),
            Err(Failure::GroupSurvived)
        );
        assert_eq!(
            verdict(E::LeaderExited, false, L::Unreaped, true),
            Err(Failure::Unreaped)
        );
        assert_eq!(
            verdict(E::LeaderExited, false, L::Failed, false),
            Err(Failure::PipeHeld)
        );
        assert_eq!(
            verdict(E::LeaderExited, false, L::Failed, true),
            Err(Failure::Nonzero)
        );
        assert_eq!(
            verdict(E::LeaderExited, false, L::Succeeded, false),
            Ok(true)
        );
        assert_eq!(
            verdict(E::LeaderExited, false, L::Succeeded, true),
            Ok(false)
        );
    }

    #[test]
    fn repeated_timeouts_do_not_leak_threads() {
        fn threads() -> usize {
            std::fs::read_dir("/proc/self/task")
                .map(|d| d.count())
                .unwrap_or(0)
        }
        let quick = Limits {
            timeout: Duration::from_millis(150),
            ..fast()
        };
        let before = threads();
        for _ in 0..5 {
            let _ = run_bounded(&mut sh("sleep 60"), quick, false);
        }
        // Other tests run concurrently; 5 leaked reader pairs would be +10.
        let mut ok = false;
        for _ in 0..100 {
            if threads() <= before + 6 {
                ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(ok, "reader threads leaked");
    }

    #[test]
    fn installer_verify_refuses_bin_symlink_escaping_staging() {
        let base = tempfile::tempdir_in("/tmp").unwrap();
        let staging = base.path().join("staging");
        std::fs::create_dir_all(staging.join("node_modules/.bin")).unwrap();
        let outside = base.path().join("outside");
        std::fs::write(&outside, b"outside").unwrap();
        match thegn_core::fsperm::create_symlink(
            &outside,
            &staging.join("node_modules/.bin/x"),
            false,
        ) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return;
            }
            Err(error) => panic!("create escaping symlink: {error}"),
        }
        let result = verify_staged_binary(&staging, Path::new("node_modules/.bin/x"));
        assert!(
            matches!(result, Err(error) if error.to_string().contains("outside its staging directory"))
        );
    }

    #[test]
    fn installer_verify_follows_in_staging_bin_symlink() {
        let staging = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::create_dir_all(staging.path().join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(staging.path().join("node_modules/.bin")).unwrap();
        std::fs::write(staging.path().join("node_modules/pkg/cli.js"), b"#!cli").unwrap();
        make_executable(&staging.path().join("node_modules/pkg/cli.js")).unwrap();
        let link = staging.path().join("node_modules/.bin/x");
        match thegn_core::fsperm::create_symlink(Path::new("../pkg/cli.js"), &link, false) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return;
            }
            Err(error) => panic!("create in-staging symlink: {error}"),
        }
        let staged =
            verify_staged_binary(staging.path(), Path::new("node_modules/.bin/x")).unwrap();
        assert_eq!(staged.target_rel, Path::new("node_modules/pkg/cli.js"));
        assert_eq!(
            staged.sha256,
            thegn_core::util::hex_lower(Sha256::digest(b"#!cli"))
        );
    }

    #[test]
    fn installer_verify_refuses_dangling_and_directory_targets() {
        let staging = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::create_dir_all(staging.path().join("bin")).unwrap();
        let dangling = staging.path().join("bin/dangling");
        match thegn_core::fsperm::create_symlink(Path::new("missing"), &dangling, false) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return;
            }
            Err(error) => panic!("create dangling symlink: {error}"),
        }
        assert!(verify_staged_binary(staging.path(), Path::new("bin/dangling")).is_err());
        std::fs::create_dir(staging.path().join("bin/directory")).unwrap();
        assert!(verify_staged_binary(staging.path(), Path::new("bin/directory")).is_err());
    }

    #[test]
    fn installer_provenance_is_owner_only_and_promoted_with_the_install() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let managed = root.path().join("tool");
        let staging = tempfile::Builder::new()
            .prefix(".tool.staging-")
            .tempdir_in(root.path())
            .unwrap();
        std::fs::create_dir_all(staging.path().join("bin")).unwrap();
        std::fs::write(staging.path().join("bin/x"), b"new").unwrap();
        make_executable(&staging.path().join("bin/x")).unwrap();
        std::fs::write(staging.path().join(".crates2.json"), b"{}").unwrap();
        let tool = ManagedTool::npm("x", "pkg", "x", "1.2.3");
        let bin_rel = Path::new("bin/x");
        let staged = verify_staged_binary(staging.path(), bin_rel).unwrap();
        let record = provenance_record(
            staging.path(),
            &tool,
            "cargo",
            "pkg",
            bin_rel,
            &staged,
            InstallerContainment::Bwrap,
        )
        .unwrap();
        write_provenance(staging.path(), &record).unwrap();
        promote_staging(staging.path(), &managed, bin_rel).unwrap();
        let record_text = std::fs::read_to_string(managed.join(".thegn-provenance.json")).unwrap();
        let promoted: serde_json::Value = serde_json::from_str(&record_text).unwrap();
        assert_eq!(promoted["schema"], 1);
        assert_eq!(promoted["tool"], "x");
        assert_eq!(promoted["source"], "cargo");
        assert_eq!(promoted["package"], "pkg");
        assert_eq!(promoted["version"], "1.2.3");
        assert_eq!(
            promoted["binary_sha256"],
            thegn_core::util::hex_lower(Sha256::digest(b"new"))
        );
        assert_eq!(promoted["binary"], "bin/x");
        assert_eq!(promoted["binary_target"], "bin/x");
        assert_eq!(promoted["lockfiles"][0]["path"], ".crates2.json");
        assert_eq!(
            promoted["lockfiles"][0]["sha256"],
            thegn_core::util::hex_lower(Sha256::digest(b"{}"))
        );
        assert_eq!(promoted["containment"], "bwrap");
        assert!(promoted["installed_at_ms"].as_u64().is_some());
        if let Some(mode) =
            thegn_core::fsperm::mode_bits(&managed.join(".thegn-provenance.json")).unwrap()
        {
            assert_eq!(mode, 0o600);
        }
    }

    // Positive control: checks owner-only permissions and parent-directory tightening.
    #[test]
    fn write_provenance_tightens_the_staging_directory_and_publishes_owner_only() {
        let staging = tempfile::tempdir().unwrap();
        if crate::platform::test_mode_bits_supported() {
            crate::platform::test_set_mode(staging.path(), 0o755).unwrap();
        }

        write_provenance(staging.path(), &serde_json::json!({"schema": 1})).unwrap();

        let record = staging.path().join(".thegn-provenance.json");
        assert!(record.is_file());
        if let Some(mode) = thegn_core::fsperm::mode_bits(staging.path()).unwrap() {
            assert_eq!(mode & 0o777, 0o700);
        }
        if let Some(mode) = thegn_core::fsperm::mode_bits(&record).unwrap() {
            assert_eq!(mode & 0o777, 0o600);
        }

        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("target");
        let symlinked = parent.path().join("staging");
        std::fs::create_dir(&target).unwrap();
        thegn_core::fsperm::ensure_private_dir(&target).unwrap();
        if thegn_core::fsperm::create_symlink(&target, &symlinked, true).is_err() {
            return;
        }

        assert!(write_provenance(&symlinked, &serde_json::json!({"schema": 1})).is_err());
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    }

    fn promoted_provenance_fixture() -> (TempDir, PathBuf, ManagedTool, PathBuf) {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let managed = root.path().join("tool");
        let staging = tempfile::Builder::new()
            .prefix(".tool.staging-")
            .tempdir_in(root.path())
            .unwrap();
        std::fs::create_dir_all(staging.path().join("bin")).unwrap();
        std::fs::write(staging.path().join("bin/x"), b"verified binary").unwrap();
        make_executable(&staging.path().join("bin/x")).unwrap();
        let tool = ManagedTool::cargo("x", "pkg", "x", "1.2.3");
        let bin_rel = PathBuf::from("bin/x");
        let staged = verify_staged_binary(staging.path(), &bin_rel).unwrap();
        let record = provenance_record(
            staging.path(),
            &tool,
            "cargo",
            "pkg",
            &bin_rel,
            &staged,
            InstallerContainment::Bwrap,
        )
        .unwrap();
        write_provenance(staging.path(), &record).unwrap();
        promote_staging(staging.path(), &managed, &bin_rel).unwrap();
        (root, managed, tool, bin_rel)
    }

    #[test]
    fn provenance_status_reports_a_verified_install() {
        let (_root, managed, tool, bin_rel) = promoted_provenance_fixture();
        assert_eq!(
            provenance_status_at(&tool, &managed, &bin_rel),
            ProvenanceStatus::Verified
        );
    }

    #[test]
    fn provenance_status_reports_a_swapped_binary_as_mismatch() {
        let (_root, managed, tool, bin_rel) = promoted_provenance_fixture();
        std::fs::write(managed.join(&bin_rel), b"replacement binary").unwrap();
        assert!(matches!(
            provenance_status_at(&tool, &managed, &bin_rel),
            ProvenanceStatus::Mismatch(reason)
                if reason.contains("does not match its install record")
        ));
    }

    #[test]
    fn provenance_status_reports_a_missing_record() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let managed = root.path().join("tool");
        let bin_rel = PathBuf::from("bin/x");
        std::fs::create_dir_all(managed.join("bin")).unwrap();
        std::fs::write(managed.join(&bin_rel), b"legacy binary").unwrap();
        let tool = ManagedTool::cargo("x", "pkg", "x", "1.2.3");
        assert_eq!(
            provenance_status_at(&tool, &managed, &bin_rel),
            ProvenanceStatus::MissingRecord
        );
    }

    #[test]
    fn provenance_status_reports_not_installed() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let managed = root.path().join("tool");
        std::fs::create_dir_all(&managed).unwrap();
        let tool = ManagedTool::cargo("x", "pkg", "x", "1.2.3");
        assert_eq!(
            provenance_status_at(&tool, &managed, Path::new("bin/x")),
            ProvenanceStatus::NotInstalled
        );
    }

    #[test]
    fn provenance_status_is_not_applicable_for_release_downloads() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let tool = ManagedTool::github(
            "unreviewed-tool",
            "example/unreachable",
            "0.1.0",
            vec![thegn_core::managed_tool::AssetRule {
                os: Os::current().unwrap(),
                arch: Arch::current().unwrap(),
                asset: "unreviewed-tool.tar.gz".to_string(),
            }],
        )
        .with_layout(root.path().to_path_buf(), "bin/unreviewed-tool", ".version");
        assert_eq!(
            provenance_status_at(&tool, root.path(), Path::new("bin/unreviewed-tool")),
            ProvenanceStatus::NotApplicable
        );
    }

    #[test]
    fn provenance_status_and_install_agree_on_the_source() {
        let (_root, _managed, tool, _bin_rel) = promoted_provenance_fixture();
        assert_eq!(provenance_source(&tool), Some(("cargo", "pkg")));
        let npm = ManagedTool::npm("x", "pkg", "x", "1.2.3");
        assert_eq!(provenance_source(&npm), Some(("npm", "pkg")));
    }

    #[test]
    fn provenance_check_verifies_a_promoted_install() {
        let (_root, managed, tool, bin_rel) = promoted_provenance_fixture();
        assert_eq!(
            check_installed_provenance(&managed, &tool, "cargo", "pkg", &bin_rel),
            ProvenanceCheck::Verified
        );
    }

    #[test]
    fn provenance_check_flags_a_swapped_binary() {
        let (_root, managed, tool, bin_rel) = promoted_provenance_fixture();
        std::fs::write(managed.join(&bin_rel), b"replacement binary").unwrap();
        assert!(matches!(
            check_installed_provenance(&managed, &tool, "cargo", "pkg", &bin_rel),
            ProvenanceCheck::Mismatch(reason)
                if reason.contains("does not match its install record")
        ));
    }

    #[test]
    fn provenance_check_reports_a_missing_record() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let managed = root.path().join("tool");
        std::fs::create_dir_all(managed.join("bin")).unwrap();
        std::fs::write(managed.join("bin/x"), b"legacy binary").unwrap();
        let tool = ManagedTool::cargo("x", "pkg", "x", "1.2.3");
        assert_eq!(
            check_installed_provenance(&managed, &tool, "cargo", "pkg", Path::new("bin/x")),
            ProvenanceCheck::Missing
        );
    }

    #[test]
    fn provenance_check_refuses_another_version() {
        let (_root, managed, _tool, bin_rel) = promoted_provenance_fixture();
        let other_version = ManagedTool::cargo("x", "pkg", "x", "1.2.4");
        assert!(matches!(
            check_installed_provenance(&managed, &other_version, "cargo", "pkg", &bin_rel),
            ProvenanceCheck::Mismatch(reason) if reason.contains("version")
        ));
    }

    #[test]
    fn provenance_check_refuses_another_package() {
        let (_root, managed, tool, bin_rel) = promoted_provenance_fixture();
        assert!(matches!(
            check_installed_provenance(&managed, &tool, "cargo", "other-pkg", &bin_rel),
            ProvenanceCheck::Mismatch(reason) if reason.contains("package")
        ));
    }

    #[test]
    fn provenance_check_refuses_an_unparsable_record() {
        let (_root, managed, tool, bin_rel) = promoted_provenance_fixture();
        thegn_core::fsperm::ensure_private_dir(&managed).unwrap();
        thegn_core::fsperm::open_private_dir(&managed)
            .unwrap()
            .write_owner_only_atomic(".thegn-provenance.json", b"not json")
            .unwrap();
        assert!(matches!(
            check_installed_provenance(&managed, &tool, "cargo", "pkg", &bin_rel),
            ProvenanceCheck::Mismatch(reason) if reason.contains("valid JSON")
        ));
    }

    #[test]
    fn provenance_check_refuses_a_group_readable_record() {
        use std::os::unix::fs::PermissionsExt;

        let (_root, managed, tool, bin_rel) = promoted_provenance_fixture();
        let record = managed.join(".thegn-provenance.json");
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(matches!(
            check_installed_provenance(&managed, &tool, "cargo", "pkg", &bin_rel),
            ProvenanceCheck::Mismatch(reason) if reason.contains("readable by other users")
        ));
    }

    #[test]
    fn provenance_record_mode_ok_requires_owner_only() {
        assert!(record_mode_ok(Some(0o600)));
        assert!(record_mode_ok(Some(0o400)));
        assert!(record_mode_ok(None));
        assert!(!record_mode_ok(Some(0o640)));
        assert!(!record_mode_ok(Some(0o644)));
    }

    #[test]
    fn installed_step_maps_each_check() {
        assert_eq!(
            installed_step(ProvenanceCheck::Verified),
            InstalledStep::Use
        );
        assert_eq!(
            installed_step(ProvenanceCheck::Missing),
            InstalledStep::Reinstall
        );
        assert_eq!(
            installed_step(ProvenanceCheck::Mismatch("x".to_owned())),
            InstalledStep::Refuse("x".to_owned())
        );
    }

    #[test]
    fn installer_command_reports_containment() {
        let path = std::env::var("PATH").unwrap();
        let state = crate::testenv::IsolatedState::with_env(&[("PATH", &path)]);
        let staging = state.root().join("staging");
        let home = state.root().join("home");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let inner = [OsString::from("/bin/echo"), OsString::from("installer")];
        let (command, containment) = installer_command(
            "/bin/echo",
            &inner,
            &staging,
            &home,
            InstallerOptions {
                host_install: HostInstall::AllowUnsafe,
                what: "test-tool",
                tool_bin: None,
                bwrap_path: usable_bwrap(),
            },
        )
        .unwrap();
        let command_uses_bwrap = command.get_program().to_string_lossy().ends_with("bwrap");
        assert_eq!(
            containment == InstallerContainment::Bwrap,
            command_uses_bwrap
        );
    }

    #[test]
    fn installer_verify_refuses_absolute_in_staging_symlink() {
        let staging = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::create_dir_all(staging.path().join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(staging.path().join("node_modules/.bin")).unwrap();
        let target = staging.path().join("node_modules/pkg/cli.js");
        std::fs::write(&target, b"#!cli").unwrap();
        let link = staging.path().join("node_modules/.bin/x");
        match thegn_core::fsperm::create_symlink(&target, &link, false) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return;
            }
            Err(error) => panic!("create absolute in-staging symlink: {error}"),
        }
        let result = verify_staged_binary(staging.path(), Path::new("node_modules/.bin/x"));
        assert!(matches!(result, Err(error) if error.to_string().contains(
            "installer binary node_modules/.bin/x is an absolute symlink; refusing"
        )));
    }
}
