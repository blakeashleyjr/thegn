//! Remote worktree support: the ssh transport prefix and `GitLoc` — the shim
//! that lets every host-side git/gh read run either locally or on a remote box
//! over ssh.
//!
//! A worktree's "location" is persisted in the DB (`worktrees.location`): empty/
//! `local` for an ordinary on-host worktree, or a small JSON blob describing the
//! ssh target + remote path. The sidebar/panel/diff/PR code resolves a
//! `GitLoc::for_worktree(path)` and runs git/gh through it, so a remote worktree's
//! state shows up in the panel exactly like a local one — just over ssh.
//!
//! The interactive pane itself uses mosh (see `sandbox`); this module is the
//! *control plane* (always ssh, which — unlike mosh — can pipe non-interactive
//! commands and multiplex via ControlMaster).

use crate::remote_tripwire::Forbidden;
use crate::store::WorkspaceStore;
use crate::util;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Deadline for typed GitLoc reads, matching the thegn-svc default git read timeout.
pub const GITLOC_READ_DEADLINE: Duration = crate::git_run::READ_DEADLINE;
/// Remote checkout cleanup is best-effort and must not hold up a local delete.
/// Over ssh it covers only a rename; the delete itself runs detached.
const REMOTE_CLEANUP_DEADLINE: Duration = Duration::from_secs(10);

/// Sequencer files and BISECT_LOG are tiny; cap remote/provider capture so a
/// hostile or corrupted gitdir cannot stream unbounded data into host memory.
const GIT_PATH_READ_LIMIT: usize = 8 * 1024 * 1024;
/// Bound conditional git-path rewrites to the same wait used by svc mutations.
const GIT_PATH_LOCK_WAIT: Duration = Duration::from_secs(120);
/// Grace period for a refusing git-path writer to exit after closing stdin.
const GIT_PATH_WRITER_EOF_GRACE: Duration = Duration::from_secs(1);
/// Poll interval while waiting out that grace period.
const GIT_PATH_WRITER_POLL: Duration = Duration::from_millis(10);
static GIT_PATH_WRITE_NONCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshTarget {
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub forward_agent: bool,
    /// `-F` — an ssh_config to read instead of the user's.
    ///
    /// The three knobs below exist because a *local VM* is reachable only with
    /// them: `podman machine` writes a generated config and a dedicated key
    /// (`~/.ssh/podman-machine-default`), and regenerates the VM's host key on
    /// every `init`, so a bare `ssh -p <port> host` fails on host-key or auth
    /// before it ever runs a command. [`crate::placement::SshPlacement`] already
    /// carried them; `SshTarget` did not, so every control-plane read built its
    /// argv from host/port/forward_agent alone and silently dropped the rest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_config: Option<String>,
    /// `-J` — a jump host to reach this target through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump_host: Option<String>,
    /// `-i` — the identity file to authenticate with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// Verbatim extra `ssh` arguments, appended last so they can override.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
}

impl SshTarget {
    /// A target with no ssh knobs — an ordinary reachable host.
    ///
    /// Mirrors [`crate::placement::SshPlacement::plain`]. Deliberately not a
    /// `Default` impl: the default port would be 0, and a silently unreachable
    /// target is exactly the failure this type's knobs exist to prevent.
    pub fn plain(host: String, port: u16, forward_agent: bool) -> Self {
        Self {
            host,
            port,
            forward_agent,
            ssh_config: None,
            jump_host: None,
            identity: None,
            extra_args: Vec::new(),
        }
    }

    /// The ssh argv prefix for this target, **including** its config, jump host,
    /// identity and extra args.
    ///
    /// Every control-plane call site must go through this rather than calling
    /// [`ssh_base`] with the bare triple: the knobs are not decoration, they are
    /// what makes a target reachable at all. The ordering matches
    /// [`crate::placement::SshPlacement::ssh_base`], so a placement and a target
    /// built from the same host produce the same command.
    pub fn ssh_base(&self, batch: bool) -> Vec<String> {
        let mux = control_mux(&self.mux_key());
        let mut v = ssh_base_with(self.port, self.forward_agent, batch, &mux);
        if let Some(cfg) = &self.ssh_config {
            v.extend(["-F".to_string(), cfg.clone()]);
        }
        if let Some(j) = &self.jump_host {
            v.extend(["-J".to_string(), j.clone()]);
        }
        if let Some(id) = &self.identity {
            v.extend(["-i".to_string(), id.clone()]);
        }
        v.extend(self.extra_args.iter().cloned());
        v
    }

    /// A stable name for the connection this target resolves to: equal for two
    /// targets only when host, port and every route setting are equal (agent
    /// forwarding does not count). The same in every process and build, so it
    /// can key stored state.
    pub fn connection_id(&self) -> String {
        control_socket_name(&self.mux_key())
    }

    /// The connection-sharing key: every field that decides which ssh master
    /// this target may use.
    pub fn mux_key(&self) -> MuxKey<'_> {
        MuxKey {
            host: &self.host,
            port: self.port,
            ssh_config: self.ssh_config.as_deref(),
            identity: self.identity.as_deref(),
            jump_host: self.jump_host.as_deref(),
            extra_args: &self.extra_args,
        }
    }
}

/// Everything that decides which ssh master a call may share: two calls share
/// a ControlMaster only when every field is equal. Per-session settings (agent
/// forwarding, batch mode) are left out, so a pane and the control plane keep
/// sharing one master.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxKey<'a> {
    /// Verbatim host string: `user@host` or a bare host.
    pub host: &'a str,
    pub port: u16,
    /// `-F`.
    pub ssh_config: Option<&'a str>,
    /// `-i`.
    pub identity: Option<&'a str>,
    /// `-J`.
    pub jump_host: Option<&'a str>,
    pub extra_args: &'a [String],
}

/// Whether ssh connection sharing (ControlMaster) is used for one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMux {
    /// Share one master over the socket at `path`: the literal ControlPath
    /// handed to ssh (no `%` tokens), and so also the socket that master
    /// hygiene and doctor probe.
    Auto { path: PathBuf },
    /// No sharing: `ControlMaster=no`, `ControlPath=none`.
    Off(MuxOffReason),
}

/// Why connection sharing is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxOffReason {
    /// Win32-OpenSSH has no ControlMaster.
    WindowsOpenSsh,
    /// The socket path would exceed [`SUN_PATH_BUDGET`].
    PathTooLong,
    /// The run dir holds whitespace, a quote, a backslash, a `%` or a control
    /// byte: ssh would split or percent-expand the `ControlPath` option.
    UnsafePath,
    /// The caller knows no host (the bare [`ssh_base`] wrapper).
    NoHost,
    /// A jump route: thegn does not share masters through a bastion.
    JumpHost,
    /// The extra args name their own control socket (`-S`): that socket and
    /// its master belong to the user, so thegn passes no multiplexing options
    /// and hygiene never touches it.
    UserSocket,
}

impl MuxOffReason {
    /// The reason in words, for doctor.
    pub fn as_str(self) -> &'static str {
        match self {
            MuxOffReason::WindowsOpenSsh => "Win32-OpenSSH has no ControlMaster",
            MuxOffReason::PathTooLong => "control socket path too long",
            MuxOffReason::UnsafePath => "control socket path has characters ssh cannot take",
            MuxOffReason::NoHost => "no host",
            MuxOffReason::JumpHost => "explicit jump host",
            MuxOffReason::UserSocket => "extra args set their own control socket (-S)",
        }
    }
}

/// The longest control socket path thegn hands ssh: macOS `sun_path` is 104
/// bytes including the NUL, ssh appends a 17-byte temporary suffix while
/// binding, and 2 bytes of margin. Stricter than Linux's 108.
pub const SUN_PATH_BUDGET: usize = 84;

/// The socket file name for `key`: `ssh-` plus 16 hex digits of a SHA-256 over
/// every field. Each field is written as a tag byte, its length and its bytes
/// (an absent option writes nothing), so different keys never encode alike.
/// The name must not change between processes or builds.
fn control_socket_name(key: &MuxKey<'_>) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"thegn-ssh-mux-v1\0");
    let mut field = |tag: u8, value: &str| {
        hasher.update([tag]);
        hasher.update((value.len() as u64).to_le_bytes());
        hasher.update(value.as_bytes());
    };
    field(b'h', key.host);
    field(b'p', &key.port.to_string());
    if let Some(ssh_config) = key.ssh_config {
        field(b'F', ssh_config);
    }
    if let Some(identity) = key.identity {
        field(b'i', identity);
    }
    if let Some(jump_host) = key.jump_host {
        field(b'J', jump_host);
    }
    for arg in key.extra_args {
        field(b'x', arg);
    }
    let hex = util::hex_lower(hasher.finalize());
    format!("ssh-{}", &hex[..16])
}

/// Whether extra ssh args name their own control socket with `-S`, which ssh
/// applies over any `-o ControlPath`. An `-o ControlPath=` in the extra args
/// does not count: ssh keeps the first value, which is thegn's.
fn names_control_socket(args: &[String]) -> bool {
    // ssh flags that consume a value: the rest of the word, or the next word.
    const TAKES_VALUE: &str = "BbcDEeFIiJLlmOoPpQRWw";
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let Some(flags) = arg.strip_prefix('-') else {
            continue;
        };
        let mut flags = flags.chars();
        while let Some(flag) = flags.next() {
            if flag == 'S' {
                return true;
            }
            if TAKES_VALUE.contains(flag) {
                if flags.as_str().is_empty() {
                    args.next();
                }
                break;
            }
        }
    }
    false
}

/// The multiplexing decision for `key` on `os`, with sockets under `run_dir`.
/// Pure. Off on Windows, when the extra args set `-S`, through a jump host,
/// under a run dir ssh would mangle, and when the socket path is over
/// [`SUN_PATH_BUDGET`] bytes (warned once per process).
pub fn control_mux_on(
    os: crate::sandbox_backend::HostOs,
    run_dir: &Path,
    key: &MuxKey<'_>,
) -> ControlMux {
    if os == crate::sandbox_backend::HostOs::Windows {
        return ControlMux::Off(MuxOffReason::WindowsOpenSsh);
    }
    if names_control_socket(key.extra_args) {
        return ControlMux::Off(MuxOffReason::UserSocket);
    }
    if key.jump_host.is_some() {
        return ControlMux::Off(MuxOffReason::JumpHost);
    }
    // The path rides as one `-o ControlPath=…` word, which ssh tokenizes
    // (whitespace, quotes, backslashes) and expands (`%`, `~`, `${…}`): such
    // a run dir would make every multiplexed call fail, so share nothing instead.
    let unsafe_for_ssh = run_dir.to_str().is_none_or(|text| {
        text.contains("//")
            || text.chars().any(|c| {
                c.is_whitespace()
                    || c.is_control()
                    || matches!(c, '"' | '\'' | '\\' | '%' | '~' | '$')
            })
    });
    if unsafe_for_ssh {
        return ControlMux::Off(MuxOffReason::UnsafePath);
    }
    let path = run_dir.join(control_socket_name(key));
    if path.as_os_str().len() > SUN_PATH_BUDGET {
        static LONG_PATH_WARN: std::sync::Once = std::sync::Once::new();
        LONG_PATH_WARN.call_once(|| {
            tracing::warn!(
                target: "thegn::ssh",
                host = key.host,
                budget = SUN_PATH_BUDGET,
                "ssh control socket path too long; connection sharing is off"
            );
        });
        return ControlMux::Off(MuxOffReason::PathTooLong);
    }
    ControlMux::Auto { path }
}

/// [`control_mux_on`] for this host, with sockets under `<thegn_dir>/run`.
pub fn control_mux(key: &MuxKey<'_>) -> ControlMux {
    control_mux_on(
        crate::sandbox_backend::host_os(),
        &util::thegn_dir().join("run"),
        key,
    )
}

/// The ssh options for a multiplexing decision. None for a user-managed
/// socket: `ControlMaster=no` would override the user's own later options.
pub fn mux_args(mux: &ControlMux, persist_secs: u64) -> Vec<String> {
    match mux {
        ControlMux::Auto { path } => vec![
            "-o".into(),
            "ControlMaster=auto".into(),
            "-o".into(),
            format!("ControlPath={}", path.display()),
            "-o".into(),
            format!("ControlPersist={persist_secs}"),
        ],
        ControlMux::Off(MuxOffReason::UserSocket) => Vec::new(),
        ControlMux::Off(_) => vec![
            "-o".into(),
            "ControlMaster=no".into(),
            "-o".into(),
            "ControlPath=none".into(),
        ],
    }
}

/// The ssh argv prefix (without the host) for `port`, with no connection
/// sharing (the caller knows no host). Every caller that knows its host goes
/// through [`SshTarget::ssh_base`] or
/// [`crate::placement::SshPlacement::ssh_base`], which multiplex.
pub fn ssh_base(port: u16, forward_agent: bool, batch: bool) -> Vec<String> {
    ssh_base_with(
        port,
        forward_agent,
        batch,
        &ControlMux::Off(MuxOffReason::NoHost),
    )
}

/// The ssh argv prefix (without the host) for `port`, with the multiplexing
/// decision `mux` so the panel's frequent git polls reuse one connection.
///
/// `batch` is for the *control plane* (git/gh reads, container lifecycle): it adds
/// `BatchMode=yes` so a missing key fails fast instead of prompting for a password
/// on a captured (non-interactive) channel and stealing the pane's stdin. The
/// interactive pane (mosh/ssh) passes `batch = false` so auth prompts still work.
pub fn ssh_base_with(port: u16, forward_agent: bool, batch: bool, mux: &ControlMux) -> Vec<String> {
    let tune = crate::remote_tune::ssh_tune();
    let mut v = vec!["ssh".to_string()];
    if port != 22 {
        v.push("-p".into());
        v.push(port.to_string());
    }
    if forward_agent {
        v.push("-A".into());
    }
    if batch {
        v.push("-o".into());
        v.push("BatchMode=yes".into());
    }
    v.push("-o".into());
    v.push(format!("ConnectTimeout={}", tune.connect_timeout_secs));
    // Keepalives so a lossy link (cellular, flappy Tailscale relay) is detected
    // as *dead* by ssh in ~interval×count seconds instead of hanging a
    // control-plane exec until the caller's deadline kills it — and so a
    // healthy-but-quiet multiplexed master isn't dropped by a NAT timeout.
    v.extend(crate::remote_tune::keepalive_args(tune));
    // Multiplex so the panel's frequent git polls reuse one connection (and the
    // interactive pane's master serves later control-plane calls without re-auth).
    // The ControlPath's parent (`<thegn_dir>/run`) is created by the compositor
    // at startup, but a headless CLI (`thegn host provision`, `pr`, `diff`, …)
    // can run before that ever happens — ensure it once so ssh can bind the socket
    // (otherwise ControlMaster fails with "cannot bind to path … No such file").
    if let ControlMux::Auto { path } = mux {
        static RUN_DIR_ONCE: std::sync::Once = std::sync::Once::new();
        let rd = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| util::thegn_dir().join("run"));
        // best-effort: if the mkdir fails, ssh reports the bind error as before.
        RUN_DIR_ONCE.call_once(move || {
            let _ = std::fs::create_dir_all(rd);
        });
    }
    v.extend(mux_args(mux, u64::from(tune.control_persist_secs)));
    v
}

/// The ControlMaster socket path ssh is given for this target, verbatim (no
/// `%` expansion), so master hygiene probes exactly the socket ssh binds.
///
/// `None` when connection sharing is off for this target ([`control_mux`]):
/// there is no socket to check or clear.
pub fn control_path(key: &MuxKey<'_>) -> Option<PathBuf> {
    match control_mux(key) {
        ControlMux::Auto { path } => Some(path),
        ControlMux::Off(_) => None,
    }
}

/// Resolve the remote `$HOME` over ssh, so we can store absolute remote paths
/// (a `~` would not survive the shell-quoting in the git shim).
pub fn remote_home(ssh: &SshTarget) -> Option<String> {
    remote_home_diagnostic(ssh).ok()
}

/// Resolve the remote `$HOME` over ssh, preserving command diagnostics on failure.
pub fn remote_home_diagnostic(ssh: &SshTarget) -> Result<String, String> {
    remote_home_probe(ssh, std::ffi::OsStr::new("ssh"), GITLOC_READ_DEADLINE)
}

/// Run the `$HOME` probe over the given ssh executable. Tests drive this seam
/// with a fake ssh program and a short deadline so the production argv, cap
/// and timeout are what regress.
fn remote_home_probe(
    ssh: &SshTarget,
    program: &std::ffi::OsStr,
    deadline: Duration,
) -> Result<String, String> {
    let mut argv = ssh.ssh_base(true);
    // `--` ends option parsing: a recorded host spelled `-oProxyCommand=…`
    // must stay a destination, never become a local ssh option.
    argv.push("--".into());
    argv.push(ssh.host.clone());
    argv.push(ssh_remote_command("printf %s \"$HOME\""));
    let mut command = Command::new(program);
    command.args(&argv[1..]);
    remote_home_from_command(command, deadline)
}

/// Most bytes accepted for a remote `$HOME` answer: far above any real path,
/// small enough that a hostile remote cannot stream into host memory.
const REMOTE_HOME_STDOUT_CAP: usize = 16 * 1024;

/// Run the `$HOME` probe bounded in time and output: the remote side can
/// accept the session and then never exit, or print without end.
fn remote_home_from_command(mut command: Command, deadline: Duration) -> Result<String, String> {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let policy = crate::git_run::GitPolicy {
        deadline,
        stdout_cap: REMOTE_HOME_STDOUT_CAP,
        stderr_tail: 4096,
        empty_ok: true,
    };
    match crate::git_run::run_command(&mut command, &policy, &cancel) {
        crate::git_run::GitOutcome::Ok(bytes) => remote_home_from_stdout(&bytes),
        crate::git_run::GitOutcome::EmptyOk | crate::git_run::GitOutcome::EmptyRefused => {
            Err("ssh returned an empty $HOME".to_string())
        }
        crate::git_run::GitOutcome::Exit { code, stderr_tail } => {
            Err(remote_home_failure(code, &stderr_tail))
        }
        crate::git_run::GitOutcome::Spawn(error) => Err(format!("could not start ssh: {error}")),
        crate::git_run::GitOutcome::Timeout => Err(format!(
            "ssh did not report $HOME within {}s",
            deadline.as_secs_f32()
        )),
        crate::git_run::GitOutcome::OutputLimit(_) => Err(format!(
            "ssh returned more than {REMOTE_HOME_STDOUT_CAP} bytes for $HOME"
        )),
        other => Err(format!("ssh $HOME probe failed: {other}")),
    }
}

/// Accept the remote's `$HOME` answer only when it is an absolute path with no
/// control bytes: the remote host is untrusted, and its answer becomes stored
/// remote paths and user-visible text. The only tolerated deviation is at most
/// one final newline; bytes are never lossily decoded or trimmed.
fn remote_home_from_stdout(stdout: &[u8]) -> Result<String, String> {
    let s = std::str::from_utf8(stdout)
        .map_err(|_| "ssh returned a $HOME that is not valid UTF-8".to_string())?;
    let s = s.strip_suffix('\n').unwrap_or(s);
    if s.is_empty() {
        Err("ssh returned an empty $HOME".to_string())
    } else if !s.starts_with('/') || s.chars().any(char::is_control) {
        Err(
            "ssh returned an unusable $HOME (not an absolute path, or it holds control characters)"
                .to_string(),
        )
    } else {
        Ok(s.to_string())
    }
}

/// Encode a remote script as data so ssh's remote login shell never parses its
/// contents. The wrapper uses only shell syntax stable across common login
/// shells; `/bin/sh` then interprets the decoded script.
pub fn ssh_remote_command(script: &str) -> String {
    let body = ssh_remote_command_body(script);
    format!("/bin/sh -c '{body}'")
}

/// The PATH for remote commands that need common package manager and
/// user-installed binaries: the remote's own PATH, with rustup's directory
/// before it and the Homebrew, Podman installer and Nix directories after it.
pub const REMOTE_PATH_DIRS: &str = "$HOME/.cargo/bin:$PATH:/opt/homebrew/bin:/usr/local/bin:/opt/podman/bin:$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin";

/// POSIX shell statements that set and export [`REMOTE_PATH_DIRS`] as PATH for
/// remote scripts. It must come before any `set -u`: `$USER` may be unset.
pub const REMOTE_PATH_PRELUDE: &str = "PATH=\"$HOME/.cargo/bin:$PATH:/opt/homebrew/bin:/usr/local/bin:/opt/podman/bin:$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin\"; export PATH; ";

/// The POSIX shell body used by the SSH wrapper. Kept separate so mosh can
/// pass `/bin/sh`, `-c`, and the body as distinct server arguments.
pub(crate) fn ssh_remote_command_body(script: &str) -> String {
    let payload = base64_encode(script.as_bytes());
    format!(
        "if decoded=$(printf %s {payload} | base64 -d 2>/dev/null); then :; \
         elif decoded=$(printf %s {payload} | base64 -D 2>/dev/null); then :; \
         else exit 1; fi; eval \"$decoded\""
    )
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied();
        let third = chunk.get(2).copied();
        encoded.push(TABLE[usize::from(first >> 2)] as char);
        encoded
            .push(TABLE[usize::from(((first & 0x03) << 4) | (second.unwrap_or(0) >> 4))] as char);
        encoded.push(match second {
            Some(second) => {
                TABLE[usize::from(((second & 0x0f) << 2) | (third.unwrap_or(0) >> 6))] as char
            }
            None => '=',
        });
        encoded.push(third.map_or('=', |third| TABLE[usize::from(third & 0x3f)] as char));
    }
    encoded
}

fn remote_home_failure(status: Option<i32>, stderr: &str) -> String {
    // The remote writes this stderr: drop control bytes (terminal escapes)
    // before it reaches an error the UI shows, keeping line structure.
    let stderr: String = stderr
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    let stderr = stderr.trim();
    let tail = if stderr.len() > 4096 {
        let mut start = stderr.len() - 4096;
        while !stderr.is_char_boundary(start) {
            start += 1;
        }
        &stderr[start..]
    } else {
        stderr
    };
    match (status, tail.is_empty()) {
        (Some(code), false) => format!("ssh exited with status {code}: {tail}"),
        (Some(code), true) => format!("ssh exited with status {code} without stderr"),
        (None, false) => format!("ssh was terminated: {tail}"),
        (None, true) => "ssh was terminated without stderr".to_string(),
    }
}

/// Serialized form stored in `worktrees.location` for an ssh remote.
///
/// The ssh knobs are `#[serde(default, skip_serializing_if …)]` so a row written
/// before they existed still deserializes and a target that uses none of them
/// still serializes to the same three-field JSON — the location string is
/// compared and rewritten, so churning it would be a needless DB write on every
/// hydrate.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RemoteLoc {
    host: String,
    port: u16,
    #[serde(default)]
    forward_agent: bool,
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssh_config: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jump_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extra_args: Vec<String>,
}

/// Serialized form stored in `worktrees.location` for a managed-provider
/// (e.g. Sprites) worktree: the control-plane exec prefix that runs a command
/// *inside* the environment, plus the worktree's path inside it. Distinguished
/// from `RemoteLoc` by the required `control_prefix` field (no `host`).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProviderLoc {
    control_prefix: Vec<String>,
    path: String,
}

/// Where a worktree's git data lives — local on disk, on a remote over ssh, or
/// inside a managed-provider sandbox reached via a control-plane exec prefix.
/// All three drive the same control-plane git/gh/cli/sh reads the chrome shows.
#[derive(Debug, Clone)]
pub enum GitLoc {
    Local(PathBuf),
    Remote {
        ssh: SshTarget,
        path: String,
    },
    /// `control_prefix` runs a command in the env, e.g.
    /// `["sprite","exec","-s","<name>","--"]`; `path` is the worktree dir inside
    /// the env (e.g. `/workspace`). Built from a `Placement::Provider`.
    Provider {
        control_prefix: Vec<String>,
        path: String,
    },
}

impl GitLoc {
    /// Resolve a worktree location without treating a DB failure as local.
    /// A genuinely absent row still means a local worktree.
    #[track_caller]
    pub fn for_worktree_checked(path: &Path) -> Result<GitLoc, String> {
        let p = path
            .to_str()
            .ok_or_else(|| "worktree path is not valid UTF-8".to_string())?;
        let db = crate::db::Db::open().map_err(|e| format!("open worktree location DB: {e}"))?;
        let loc = db
            .location_for(p)
            .map_err(|e| format!("read worktree location: {e}"));
        Self::from_checked_lookup(p, loc)
    }

    fn from_checked_lookup(
        path: &str,
        location: Result<Option<String>, String>,
    ) -> Result<GitLoc, String> {
        match location {
            Ok(Some(location)) if !location.trim().is_empty() && location.trim() != "local" => {
                let parsed = Self::from_db(path, Some(location.as_str()));
                if matches!(&parsed, GitLoc::Local(_)) {
                    return Err("unrecognised worktree location".into());
                }
                Ok(parsed)
            }
            Ok(location) => Ok(Self::from_db(path, location.as_deref())),
            Err(error) => Err(error),
        }
    }

    /// Resolve a worktree path's location from the DB. Local on any miss, so
    /// existing/local worktrees behave exactly as before.
    #[track_caller]
    pub fn for_worktree(path: &Path) -> GitLoc {
        let p = path.to_string_lossy().into_owned();
        let loc = crate::db::Db::open()
            .ok()
            .and_then(|db| db.location_for(&p).ok().flatten());
        Self::from_db(&p, loc.as_deref())
    }

    /// [`GitLoc::for_worktree`] through a handle the caller already holds: no
    /// second connection (and its descriptors) is opened for the lookup.
    pub fn for_worktree_in(db: &crate::db::Db, path: &Path) -> GitLoc {
        let p = path.to_string_lossy().into_owned();
        let loc = db.location_for(&p).ok().flatten();
        Self::from_db(&p, loc.as_deref())
    }

    /// Resolve a worktree's location for an operation that writes to the worktree, its branch, its PR or CI, or runs
    /// repository code. Unlike [`GitLoc::for_worktree`], a state DB that exists but cannot be opened or read, or an
    /// unrecognised recorded location, refuses: the operation must not run against the host checkout of what may be a
    /// remote or provider worktree. An absent state DB means no placement was ever recorded, so the path is local; the
    /// DB is never created here.
    #[track_caller]
    pub fn for_worktree_op(path: &Path, op: &str) -> Result<GitLoc, String> {
        Self::for_worktree_op_shared(path, op).map(|(loc, _)| loc)
    }

    /// [`GitLoc::for_worktree_op`] that also hands back the handle it read
    /// through, so a caller with more state to read shares that open instead of
    /// paying for a second one (each open re-runs the pragmas). The same
    /// refusal rules apply: an absent state DB means no placement was ever
    /// recorded, so the path is local (`Ok` with no handle — the DB is never
    /// created here), while a DB that exists but cannot be opened or read
    /// refuses.
    #[track_caller]
    pub fn for_worktree_op_shared(
        path: &Path,
        op: &str,
    ) -> Result<(GitLoc, Option<crate::db::Db>), String> {
        match crate::db::db_path().try_exists() {
            Ok(false) => return Ok((GitLoc::Local(path.to_path_buf()), None)),
            Ok(true) => {}
            Err(error) => {
                return Err(format!(
                    "{op} refused: cannot read where {} lives (stat state DB: {error}); nothing was run against the local checkout",
                    path.display()
                ));
            }
        }
        match crate::db::Db::open() {
            Ok(db) => Self::for_worktree_op_in(&db, path, op).map(|loc| (loc, Some(db))),
            Err(error) => Err(Self::op_refusal(
                path,
                op,
                &format!("open worktree location DB: {error}"),
            )),
        }
    }

    /// [`GitLoc::for_worktree_op`] over a caller's open handle (no extra open).
    ///
    /// The read and its refusals are identical (both go through
    /// `from_checked_lookup`); only the state-DB existence check and the open
    /// are the caller's, since it already holds the handle.
    pub fn for_worktree_op_in(db: &crate::db::Db, path: &Path, op: &str) -> Result<GitLoc, String> {
        let path_text = path.to_string_lossy();
        let location = db
            .location_for(path_text.as_ref())
            .map_err(|error| format!("read worktree location: {error}"));
        if path.to_str().is_none() && matches!(&location, Ok(None)) {
            return Ok(GitLoc::Local(path.to_path_buf()));
        }
        Self::from_checked_lookup(path_text.as_ref(), location)
            .map_err(|error| Self::op_refusal(path, op, &error))
    }

    fn op_refusal(path: &Path, op: &str, error: &str) -> String {
        format!(
            "{op} refused: cannot read where {} lives ({error}); nothing was run against the local checkout",
            path.display()
        )
    }
}

/// Worktree path to persisted `location`, built from rows already loaded so
/// hot loops can resolve locations without opening the database per row. A path
/// with no row resolves local, as [`GitLoc::for_worktree`] does on a DB miss.
#[derive(Debug, Clone, Default)]
pub struct WorktreeLocations {
    by_path: std::collections::HashMap<String, String>,
}

impl WorktreeLocations {
    /// Build an index from worktree rows, skipping rows without a path.
    pub fn from_rows(rows: &[crate::models::WorktreeRow]) -> Self {
        Self::from_pairs(
            rows.iter()
                .map(|row| (row.worktree.as_str(), row.location.as_str())),
        )
    }

    /// Build an index from path and location pairs, skipping empty paths.
    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let by_path = pairs
            .into_iter()
            .filter(|(path, _)| !path.is_empty())
            .map(|(path, location)| (path.to_owned(), location.to_owned()))
            .collect();
        Self { by_path }
    }

    /// Resolve a path using the indexed DB location, or local on a miss.
    pub fn loc(&self, path: &Path) -> GitLoc {
        let path = path.to_string_lossy().into_owned();
        GitLoc::from_db(&path, self.by_path.get(&path).map(String::as_str))
    }
}

impl GitLoc {
    /// Build from a worktree path + its DB `location` column value. Tries the
    /// provider blob first (has `control_prefix`), then the ssh blob (has
    /// `host`), then falls back to local — so existing local/ssh entries are
    /// unchanged.
    pub fn from_db(path: &str, location: Option<&str>) -> GitLoc {
        let Some(json) = location
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "local")
        else {
            return GitLoc::Local(PathBuf::from(path));
        };
        if let Ok(p) = serde_json::from_str::<ProviderLoc>(json)
            && !p.control_prefix.is_empty()
        {
            return GitLoc::Provider {
                control_prefix: p.control_prefix,
                path: p.path,
            };
        }
        match serde_json::from_str::<RemoteLoc>(json) {
            Ok(r) => GitLoc::Remote {
                ssh: SshTarget {
                    host: r.host,
                    port: r.port,
                    forward_agent: r.forward_agent,
                    ssh_config: r.ssh_config,
                    jump_host: r.jump_host,
                    identity: r.identity,
                    extra_args: r.extra_args,
                },
                path: r.path,
            },
            Err(_) => GitLoc::Local(PathBuf::from(path)),
        }
    }

    /// Build an interactive terminal process projection for this location.
    /// Remote commands use ssh's interactive authentication mode and the fixed
    /// login-shell-safe wrapper. Providers have no interactive prefix in
    /// their persisted location record and must fail closed.
    pub fn interactive_argv(
        &self,
        program: &[String],
    ) -> Result<(Vec<String>, Option<PathBuf>), String> {
        match self {
            GitLoc::Local(path) => {
                if !path.is_dir() {
                    return Err(format!(
                        "worktree directory is unavailable: {}",
                        path.display()
                    ));
                }
                Ok((program.to_vec(), Some(path.clone())))
            }
            GitLoc::Remote { ssh, path } => {
                if program.is_empty() {
                    return Err("custom terminal command is empty".into());
                }
                let host = checked_ssh_destination(&ssh.host)?;
                let remote = format!(
                    "{} cd {} && exec {}",
                    util::GIT_ENV_VARS
                        .iter()
                        .map(|var| format!("unset {var};"))
                        .collect::<Vec<_>>()
                        .join(" "),
                    util::sh_quote(path),
                    util::sh_join(program),
                );
                let mut argv = ssh.ssh_base(false);
                argv.push("-t".into());
                argv.push(host.to_string());
                argv.push("--".into());
                argv.push(ssh_remote_command(&util::sh_join(&[
                    "/bin/sh".into(),
                    "-lc".into(),
                    remote,
                ])));
                Ok((argv, None))
            }
            GitLoc::Provider { .. } => Err(
                "terminal output is not supported for provider worktrees; use output = \"popup\""
                    .into(),
            ),
        }
    }

    /// The DB `location` string for a remote worktree (`None` => store local).
    ///
    /// Kept as the bare-triple convenience; anything holding a real
    /// [`SshTarget`] must use [`GitLoc::remote_db_string_for`] so the ssh knobs
    /// are persisted — without them a target that needs `-i`/`-F` (every local
    /// VM) deserializes into one that cannot be reached.
    pub fn remote_db_string(host: &str, port: u16, forward_agent: bool, path: &str) -> String {
        Self::remote_db_string_for(
            &SshTarget {
                host: host.into(),
                port,
                forward_agent,
                ssh_config: None,
                jump_host: None,
                identity: None,
                extra_args: Vec::new(),
            },
            path,
        )
    }

    /// The DB `location` string for a remote worktree, carrying every ssh knob.
    pub fn remote_db_string_for(ssh: &SshTarget, path: &str) -> String {
        serde_json::to_string(&RemoteLoc {
            host: ssh.host.clone(),
            port: ssh.port,
            forward_agent: ssh.forward_agent,
            path: path.into(),
            ssh_config: ssh.ssh_config.clone(),
            jump_host: ssh.jump_host.clone(),
            identity: ssh.identity.clone(),
            extra_args: ssh.extra_args.clone(),
        })
        .unwrap_or_default()
    }

    /// The DB `location` string for a managed-provider worktree.
    pub fn provider_db_string(control_prefix: &[String], path: &str) -> String {
        serde_json::to_string(&ProviderLoc {
            control_prefix: control_prefix.to_vec(),
            path: path.into(),
        })
        .unwrap_or_default()
    }

    /// Construct a provider location directly (the worktree dir lives inside the
    /// env; `control_prefix` runs a command there).
    pub fn provider(control_prefix: Vec<String>, path: impl Into<String>) -> GitLoc {
        GitLoc::Provider {
            control_prefix,
            path: path.into(),
        }
    }

    /// Whether the worktree's git data lives off the local host (ssh OR provider)
    /// — i.e. control-plane reads must be wrapped, and gix-native reads delegate
    /// to the CLI fallback.
    pub fn is_remote(&self) -> bool {
        !matches!(self, GitLoc::Local(_))
    }

    pub fn ssh(&self) -> Option<&SshTarget> {
        match self {
            GitLoc::Remote { ssh, .. } => Some(ssh),
            GitLoc::Local(_) | GitLoc::Provider { .. } => None,
        }
    }

    /// The worktree path (local path, or the absolute path inside the remote/env).
    pub fn path(&self) -> String {
        match self {
            GitLoc::Local(p) => p.to_string_lossy().into_owned(),
            GitLoc::Remote { path, .. } => path.clone(),
            GitLoc::Provider { path, .. } => path.clone(),
        }
    }

    /// The per-worktree DB cache key: the **host-side** worktree path. Never
    /// key a cache by [`GitLoc::path()`] — for provider/remote placements that
    /// is the path *inside* the sandbox (e.g. `/workspace`), identical for
    /// every sandboxed worktree, so all their cache rows would collide into
    /// one. An associated function (not a method) because `GitLoc` does not
    /// retain the host path it was resolved from.
    pub fn worktree_cache_key(worktree: &Path) -> String {
        worktree.to_string_lossy().into_owned()
    }

    /// Best-effort removal of THIS worktree's own directory on the box it lives
    /// on (ssh remote or provider env) — the local delete path can't reach a
    /// remote checkout, so it would otherwise leak. ONLY the worktree dir is
    /// removed; the shared base image + warm volumes (labelled
    /// `thegn.managed`) are untouched. No-op for a local loc (the caller
    /// removes that itself), an empty or `~` path, or any path that resolves
    /// lexically to the root or the login dir (`/`, `//`, `/a/..`, `.`) — never
    /// `rm -rf /`.
    ///
    /// Over ssh the checkout is renamed to a `.thegn-trash.*` sibling and
    /// deleted detached on the host, so a multi-GB `target/` cannot outlive the
    /// deadline (THE-4669). A path that is not
    /// `$HOME/thegn-worktrees/<repo>/<worktree>` on the host is refused and left
    /// in place. A provider checkout has no seed root and is removed in place.
    ///
    /// THE-2731: bounded by a 10 s deadline, and complete when the ssh client
    /// exits even if a `ControlPersist` mux master it spawned keeps the
    /// inherited stdio pipes open. `Err` is for the caller to warn about.
    /// Nothing retries: a checkout that could not be renamed, or trash whose
    /// detached delete was interrupted (a host reboot, or systemd-logind with
    /// `KillUserProcesses=yes` ending the ssh session), stays on the host until
    /// it is removed by hand. `host rm-cache` only forgets database state.
    pub fn remove_remote_dir(&self) -> Result<(), String> {
        let path = self.path();
        if path.is_empty() || path == "~" || !names_a_directory_below_root(&path) {
            return Ok(());
        }
        let command = match self {
            GitLoc::Local(_) => return Ok(()),
            GitLoc::Remote { ssh, .. } => self.ssh_command(ssh, trash_checkout_script(&path)?),
            GitLoc::Provider { control_prefix, .. } => self.provider_command(
                control_prefix,
                format!("rm -rf -- {}", util::sh_quote(&path)),
            ),
        };
        run_remote_cleanup(command, REMOTE_CLEANUP_DEADLINE)
    }

    /// A `Command` running `git -C <path> <args>` — locally, or over ssh.
    #[track_caller]
    pub fn git_command(&self, args: &[&str]) -> Command {
        match self {
            GitLoc::Local(p) => {
                // Via `util::git_cmd` so the parent's repo-targeting env
                // (GIT_DIR/GIT_WORK_TREE/…) is scrubbed: this is the production
                // write layer (commits, worktree-adds, rebases), and a leaked
                // GIT_DIR pointing at the shared `.git` would make a `-C
                // <worktree>` reinit/config op write a stray `core.worktree`
                // into the shared config. See [`util::GIT_ENV_VARS`].
                util::git_cmd_with_args(p, args)
            }
            GitLoc::Remote { ssh, path } => self.ssh_command(ssh, {
                crate::remote_tripwire::note(Forbidden::Git, std::panic::Location::caller());
                let mut git = vec!["git".to_string(), "-C".into(), path.clone()];
                git.extend(args.iter().map(|s| s.to_string()));
                util::sh_join(&git)
            }),
            GitLoc::Provider {
                control_prefix,
                path,
            } => self.provider_command(control_prefix, {
                crate::remote_tripwire::note(Forbidden::Git, std::panic::Location::caller());
                let mut git = vec!["git".to_string(), "-C".into(), path.clone()];
                git.extend(args.iter().map(|s| s.to_string()));
                util::sh_join(&git)
            }),
        }
    }

    /// A `Command` running `gh <args>` with cwd = the worktree — locally, or over
    /// ssh (so `gh` auto-detects the repo from its remote on the remote host).
    #[track_caller]
    pub fn gh_command(&self, args: &[&str]) -> Command {
        crate::remote_tripwire::note(Forbidden::Forge, std::panic::Location::caller());
        match self {
            GitLoc::Local(p) => {
                let mut c = Command::new("gh");
                c.current_dir(p).args(args);
                crate::secret_env::grant(&mut c, crate::secret_env::GH_TOKEN_VARS);
                c
            }
            GitLoc::Remote { ssh, path } => {
                let mut gh = vec!["gh".to_string()];
                gh.extend(args.iter().map(|s| s.to_string()));
                let remote = format!("cd {} && {}", util::sh_quote(path), util::sh_join(&gh));
                self.ssh_command(ssh, remote)
            }
            GitLoc::Provider {
                control_prefix,
                path,
            } => {
                let mut gh = vec!["gh".to_string()];
                gh.extend(args.iter().map(|s| s.to_string()));
                let remote = format!("cd {} && {}", util::sh_quote(path), util::sh_join(&gh));
                self.provider_command(control_prefix, remote)
            }
        }
    }

    /// A `Command` running `<bin> <args>` with cwd = the worktree — locally, or
    /// over ssh. The generic sibling of [`Self::gh_command`], for the other CI
    /// provider CLIs (`glab`, `drone`, `woodpecker-cli`, `argo`, …). Like `gh`,
    /// these auto-detect the repo/remote from the working directory.
    #[track_caller]
    pub fn cli_command(&self, bin: &str, args: &[&str]) -> Command {
        crate::remote_tripwire::note(Forbidden::Forge, std::panic::Location::caller());
        match self {
            GitLoc::Local(p) => {
                let mut c = Command::new(bin);
                c.current_dir(p).args(args);
                c
            }
            GitLoc::Remote { ssh, path } => {
                let mut argv = vec![bin.to_string()];
                argv.extend(args.iter().map(|s| s.to_string()));
                let remote = format!("cd {} && {}", util::sh_quote(path), util::sh_join(&argv));
                self.ssh_command(ssh, remote)
            }
            GitLoc::Provider {
                control_prefix,
                path,
            } => {
                let mut argv = vec![bin.to_string()];
                argv.extend(args.iter().map(|s| s.to_string()));
                let remote = format!("cd {} && {}", util::sh_quote(path), util::sh_join(&argv));
                self.provider_command(control_prefix, remote)
            }
        }
    }

    /// A `Command` running an arbitrary shell script with cwd = the worktree
    /// (the custom-command seam) — `sh -c` locally, `cd … && …` over ssh.
    pub fn sh_command(&self, script: &str) -> Command {
        match self {
            GitLoc::Local(p) => {
                let mut c = Command::new("sh");
                c.arg("-c").arg(script).current_dir(p);
                // Custom `[[git_commands]]` scripts run arbitrary git; strip the
                // repo-targeting env so a stray GIT_DIR can't retarget them at
                // the shared `.git` (see [`util::GIT_ENV_VARS`]).
                for var in util::GIT_ENV_VARS {
                    c.env_remove(var);
                }
                c
            }
            GitLoc::Remote { ssh, path } => {
                self.ssh_command(ssh, format!("cd {} && {script}", util::sh_quote(path)))
            }
            GitLoc::Provider {
                control_prefix,
                path,
            } => self.provider_command(
                control_prefix,
                format!("cd {} && {script}", util::sh_quote(path)),
            ),
        }
    }

    fn ssh_command(&self, ssh: &SshTarget, remote_cmd: String) -> Command {
        let mut argv = ssh.ssh_base(true);
        // `--` ends option parsing: a recorded host spelled
        // `-oProxyCommand=…` must stay a destination, not a local ssh option.
        argv.push("--".into());
        argv.push(ssh.host.clone());
        argv.push(ssh_remote_command(&remote_cmd));
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        c
    }

    /// Wrap a shell script to run *inside* a managed-provider env via its
    /// control-plane exec prefix, e.g. `sprite exec -s <name> -- /bin/sh -lc
    /// "<script>"`. The provider/transport-agnostic sibling of
    /// `ssh_command`.
    fn provider_command(&self, control_prefix: &[String], script: String) -> Command {
        let mut argv = control_prefix.to_vec();
        argv.push("/bin/sh".into());
        argv.push("-lc".into());
        argv.push(script);
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        crate::secret_env::hand_to_self_bridge(&mut c);
        c
    }

    /// Like [`git_command`](Self::git_command), with extra environment
    /// variables. Locally they go on the `Command`; remotely they become an
    /// `env K=V … git …` prefix inside the ssh shell string (values
    /// sh-quoted), since ssh does not forward arbitrary client env.
    #[track_caller]
    pub fn git_command_env(&self, envs: &[(&str, &str)], args: &[&str]) -> Command {
        match self {
            GitLoc::Local(p) => {
                // Scrub the parent's repo-targeting env first (see
                // [`git_command`]); the caller's explicit `envs` are applied
                // after, so an intentional GIT_* override still takes effect.
                let mut c = util::git_cmd_with_args(p, args);
                for (k, v) in envs {
                    c.env(k, v);
                }
                c
            }
            GitLoc::Remote { ssh, path } => {
                crate::remote_tripwire::note(Forbidden::Git, std::panic::Location::caller());
                self.ssh_command(ssh, Self::env_git_script(envs, path, args))
            }
            GitLoc::Provider {
                control_prefix,
                path,
            } => {
                crate::remote_tripwire::note(Forbidden::Git, std::panic::Location::caller());
                self.provider_command(control_prefix, Self::env_git_script(envs, path, args))
            }
        }
    }

    /// `env K=V … git -C <path> <args>` as one sh-quoted shell string (the
    /// remote/provider form of [`git_command_env`](Self::git_command_env)).
    fn env_git_script(envs: &[(&str, &str)], path: &str, args: &[&str]) -> String {
        let mut parts = vec!["env".to_string()];
        for (k, v) in envs {
            parts.push(format!("{k}={}", util::sh_quote(v)));
        }
        parts.push("git".into());
        parts.push("-C".into());
        parts.push(util::sh_quote(path));
        parts.extend(args.iter().map(|s| util::sh_quote(s)));
        parts.join(" ")
    }

    /// Resolve a path inside the repo's private gitdir via
    /// `git rev-parse --git-path` — never a literal `.git/…`, which breaks in
    /// linked worktrees where `.git` is a redirect file.
    ///
    /// A local location reads and anchors the path losslessly, so a worktree
    /// whose path is not UTF-8 resolves to its real gitdir rather than to a
    /// lossy spelling that reads as absent. A remote or provider path is UTF-8
    /// (see [`Self::git_out_path`]).
    fn resolve_git_path(&self, rel: &str) -> std::io::Result<PathBuf> {
        let args = ["rev-parse", "--git-path", rel];
        let p = match self {
            GitLoc::Local(worktree) => util::git_out_raw(worktree, &args)
                .map_err(util::GitPathError::Git)
                .and_then(|bytes| git_path_from_single_output(&bytes, false)),
            _ => self.git_out_raw_path(&args),
        }
        .map_err(|error| match error {
            util::GitPathError::Empty => {
                std::io::Error::other(format!("git rev-parse --git-path {rel:?} returned no path"))
            }
            error => {
                std::io::Error::other(format!("git rev-parse --git-path {rel:?} failed: {error}"))
            }
        })?;
        // rev-parse may answer relative to the worktree; anchor it.
        Ok(match self {
            GitLoc::Local(worktree) if !p.is_absolute() => worktree.join(p),
            GitLoc::Local(_) => p,
            _ => {
                let text = p.to_string_lossy();
                if text.starts_with('/') {
                    PathBuf::from(text.as_ref())
                } else {
                    remote_join_path(&self.path(), &text)
                }
            }
        })
    }

    fn git_out_raw_path(&self, args: &[&str]) -> Result<PathBuf, util::GitPathError> {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let remote = !matches!(self, GitLoc::Local(_));
        match self.git_run(
            args,
            &crate::git_run::GitPolicy::read(GITLOC_READ_DEADLINE),
            &cancel,
        ) {
            crate::git_run::GitOutcome::Ok(bytes) => git_path_from_single_output(&bytes, remote),
            crate::git_run::GitOutcome::EmptyOk => Err(util::GitPathError::Empty),
            other => Err(util::GitPathError::Git(other)),
        }
    }

    fn resolve_git_common_dir(&self) -> std::io::Result<PathBuf> {
        let common_dir = self
            .git_out_raw_path(&["rev-parse", "--git-common-dir"])
            .map_err(|error| match error {
                util::GitPathError::Empty => {
                    std::io::Error::other("git rev-parse --git-common-dir returned no path")
                }
                error => {
                    std::io::Error::other(format!("git rev-parse --git-common-dir failed: {error}"))
                }
            })?;
        Ok(match self {
            GitLoc::Local(worktree) if !common_dir.is_absolute() => worktree.join(common_dir),
            GitLoc::Local(_) => common_dir,
            _ => {
                let text = common_dir.to_string_lossy();
                if text.starts_with('/') {
                    PathBuf::from(text.as_ref())
                } else {
                    remote_join_path(&self.path(), &text)
                }
            }
        })
    }

    /// Read a file inside the gitdir (e.g. `rebase-merge/git-rebase-todo`,
    /// `BISECT_LOG`). Best-effort compatibility wrapper: `None` when absent
    /// or unreadable.
    pub fn read_git_path(&self, rel: &str) -> Option<Vec<u8>> {
        // best-effort: legacy callers intentionally treat unavailable metadata as absent.
        self.read_git_path_checked(rel).ok().flatten()
    }

    /// Read a gitdir file while distinguishing absence from errors. Remote
    /// reads prefix the payload with a one-byte presence tag so transport or
    /// command failures cannot be mistaken for a missing file.
    pub fn read_git_path_checked(&self, rel: &str) -> std::io::Result<Option<Vec<u8>>> {
        self.read_git_path_checked_limited(rel, GIT_PATH_READ_LIMIT)
    }

    /// Probe whether a gitdir path exists without opening it. Absence is
    /// `false`; any probe failure is returned. Unlike `read_git_path_checked`,
    /// a FIFO, device or directory at the path cannot block the probe.
    pub fn git_path_present_checked(&self, rel: &str) -> std::io::Result<bool> {
        let p = self.resolve_git_path(rel)?;
        match self {
            GitLoc::Local(_) => match std::fs::symlink_metadata(&p) {
                Ok(_) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            },
            GitLoc::Remote { ssh, .. } => {
                let script = tagged_git_path_presence_ssh_command(&p.to_string_lossy());
                read_tagged_bounded(self.ssh_command(ssh, script), rel, 0)
                    .map(|payload| payload.is_some())
            }
            GitLoc::Provider { control_prefix, .. } => {
                let script = tagged_git_path_presence_script(&p.to_string_lossy());
                read_tagged_bounded(self.provider_command(control_prefix, script), rel, 0)
                    .map(|payload| payload.is_some())
            }
        }
    }

    fn read_git_path_checked_limited(
        &self,
        rel: &str,
        limit: usize,
    ) -> std::io::Result<Option<Vec<u8>>> {
        let p = self.resolve_git_path(rel)?;
        match self {
            GitLoc::Local(_) => match std::fs::read(&p) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match std::fs::symlink_metadata(&p) {
                        Ok(_) => Err(error),
                        Err(metadata_error)
                            if metadata_error.kind() == std::io::ErrorKind::NotFound =>
                        {
                            Ok(None)
                        }
                        Err(metadata_error) => Err(metadata_error),
                    }
                }
                Err(error) => Err(error),
            },
            GitLoc::Remote { ssh, .. } => {
                let script = tagged_git_path_read_ssh_command(&p.to_string_lossy());
                read_tagged_bounded(self.ssh_command(ssh, script), rel, limit)
            }
            GitLoc::Provider { control_prefix, .. } => {
                let script = tagged_git_path_read_script(&p.to_string_lossy());
                read_tagged_bounded(self.provider_command(control_prefix, script), rel, limit)
            }
        }
    }

    /// Write a file inside the gitdir (e.g. a prepared rebase todo).
    pub fn write_git_path(&self, rel: &str, bytes: &[u8]) -> std::io::Result<()> {
        let p = self.resolve_git_path(rel)?;
        if let GitLoc::Local(_) = self {
            let path = p.as_path();
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(std::io::Error::other(format!(
                        "refusing to write git path {rel:?} through a symlink"
                    )));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let temporary = git_path_write_temporary(path);
            crate::fsperm::write_owner_only_new(&temporary, bytes)?;
            let result = crate::fsperm::rename_replace(&temporary, path);
            if let Err(error) = &result {
                tracing::debug!(target: "thegn::remote", %error, "atomic git path replacement failed");
                match std::fs::remove_file(&temporary) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::debug!(target: "thegn::remote", %error, "could not remove temporary git path write");
                    }
                }
            }
            return result;
        }
        let p = p.to_string_lossy();
        let script = atomic_git_path_write_script(&p);
        let mut cmd = match self {
            GitLoc::Remote { ssh, .. } => {
                self.ssh_command(ssh, atomic_git_path_write_ssh_command(&p))
            }
            GitLoc::Provider { control_prefix, .. } => {
                self.provider_command(control_prefix, script)
            }
            GitLoc::Local(_) => unreachable!("handled above"),
        };
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = cmd.spawn()?;
        let st = feed_stdin_and_wait(&mut child, &[bytes])?;
        if st.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "remote write of {rel:?} failed"
            )))
        }
    }

    /// Create a private gitdir file only when no entry already exists.
    /// Unlike `write_git_path`, this never replaces an existing file.
    pub fn write_git_path_new(&self, rel: &str, bytes: &[u8]) -> std::io::Result<()> {
        let p = self.resolve_git_path(rel)?;
        if let GitLoc::Local(_) = self {
            return crate::fsperm::write_owner_only_new(&p, bytes);
        }
        let p = p.to_string_lossy();
        let mut cmd = match self {
            GitLoc::Remote { ssh, .. } => {
                self.ssh_command(ssh, exclusive_git_path_write_ssh_command(&p))
            }
            GitLoc::Provider { control_prefix, .. } => {
                self.provider_command(control_prefix, exclusive_git_path_write_script(&p))
            }
            GitLoc::Local(_) => unreachable!("handled above"),
        };
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = cmd.spawn()?;
        let status = feed_stdin_and_wait(&mut child, &[bytes])?;
        if status.success() {
            Ok(())
        } else if status.code() == Some(73) {
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("git path {rel:?} already exists"),
            ))
        } else {
            Err(std::io::Error::other(format!(
                "remote exclusive write of {rel:?} failed"
            )))
        }
    }

    /// Replace a gitdir file only while its exact current bytes still match
    /// `expected`. The file must already exist. This takes the bounded
    /// git-mutation lock and callers must not already hold it. The lock
    /// excludes other thegn writers only; git takes no lock on the todo, so an
    /// external editor can still race between check and rename.
    pub fn write_git_path_if_unchanged(
        &self,
        rel: &str,
        expected: &[u8],
        bytes: &[u8],
    ) -> std::io::Result<()> {
        self.write_git_path_if_unchanged_within(rel, expected, bytes, GIT_PATH_LOCK_WAIT)
    }

    fn write_git_path_if_unchanged_within(
        &self,
        rel: &str,
        expected: &[u8],
        bytes: &[u8],
        wait: Duration,
    ) -> std::io::Result<()> {
        let p = self.resolve_git_path(rel)?;
        if let GitLoc::Local(worktree) = self {
            let _lock = crate::util::try_lock_git_mutations_within(worktree, wait)
                .map_err(|error| {
                std::io::Error::other(format!(
                    "refusing to rewrite git path {rel:?}: git-mutation lock unavailable: {error}"
                ))
            })?;
            let path = p.as_path();
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(std::io::Error::other(format!(
                        "refusing to write git path {rel:?} through a symlink"
                    )));
                }
                Ok(_) => {}
                Err(error) => return Err(error),
            }
            let temporary = git_path_write_temporary(path);
            crate::fsperm::write_owner_only_new(&temporary, bytes)?;
            let result = (|| {
                let mut current = crate::fsperm::open_regular_file_nofollow(path)?;
                let mut current_bytes = Vec::new();
                std::io::Read::read_to_end(&mut current, &mut current_bytes)?;
                if current_bytes != expected {
                    return Err(std::io::Error::other(format!(
                        "git path {rel:?} changed on disk"
                    )));
                }
                crate::fsperm::rename_replace(&temporary, path)
            })();
            if let Err(error) = &result {
                tracing::debug!(target: "thegn::remote", %error, "conditional git path replacement failed");
                match std::fs::remove_file(&temporary) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::debug!(target: "thegn::remote", %error, "could not remove temporary conditional git path write");
                    }
                }
            }
            return result;
        }

        let p = p.to_string_lossy();
        let expected_len = expected.len();
        let common_dir = self.resolve_git_common_dir()?;
        let lock_path = remote_join_path(&common_dir.to_string_lossy(), "thegn-git.lock")
            .to_string_lossy()
            .into_owned();
        let wait_secs = wait.as_secs().max(1);
        let script = cas_git_path_write_script(&p, expected_len, &lock_path, wait_secs);
        let mut cmd = match self {
            GitLoc::Remote { ssh, .. } => self.ssh_command(
                ssh,
                cas_git_path_write_ssh_command(&p, expected_len, &lock_path, wait_secs),
            ),
            GitLoc::Provider { control_prefix, .. } => {
                self.provider_command(control_prefix, script)
            }
            GitLoc::Local(_) => unreachable!("handled above"),
        };
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = cmd.spawn()?;
        let status = feed_stdin_and_wait(&mut child, &[expected, bytes])?;
        if status.success() {
            Ok(())
        } else if status.code() == Some(42) {
            Err(std::io::Error::other(format!(
                "git path {rel:?} changed on disk"
            )))
        } else if status.code() == Some(43) {
            Err(std::io::Error::other(format!(
                "timed out waiting for git-mutation lock for {rel:?}"
            )))
        } else if status.code() == Some(44) {
            Err(std::io::Error::other(format!(
                "git-mutation lock unavailable for {rel:?} on the remote (flock(1) missing or lock path unsafe)"
            )))
        } else {
            Err(std::io::Error::other(format!(
                "conditional write of git path {rel:?} failed"
            )))
        }
    }

    /// Run a git command, returning trimmed stdout on success (None otherwise).
    pub fn git_out(&self, args: &[&str]) -> Option<String> {
        let policy = crate::git_run::GitPolicy::read(GITLOC_READ_DEADLINE);
        self.git_out_with_policy(args, &policy)
    }

    fn git_out_with_policy(
        &self,
        args: &[&str],
        policy: &crate::git_run::GitPolicy,
    ) -> Option<String> {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let outcome = self.git_run(args, policy, &cancel);
        match outcome {
            crate::git_run::GitOutcome::Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes).trim().to_string();
                (!text.is_empty()).then_some(text)
            }
            crate::git_run::GitOutcome::EmptyOk => None,
            other => {
                tracing::debug!(
                    target: "thegn::git",
                    command = args.first().copied().unwrap_or("<missing>"),
                    outcome = crate::util::git_outcome_class(&other),
                    "bounded GitLoc command failed"
                );
                None
            }
        }
    }

    /// Run a GitLoc command with bounded execution and typed outcomes, preserving
    /// successful empty output separately from exit, spawn, timeout and limit failures.
    #[track_caller]
    pub fn git_run_env(
        &self,
        envs: &[(&str, &str)],
        args: &[&str],
        policy: &crate::git_run::GitPolicy,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> crate::git_run::GitOutcome {
        if self.is_remote() {
            crate::util::note_core_git_spawn();
            crate::git_spawn_stats::record_at(args, std::panic::Location::caller());
        }
        crate::git_run::run_command(&mut self.git_command_env(envs, args), policy, cancel)
    }

    /// Run a GitLoc command with bounded execution and confirmed process cleanup.
    #[track_caller]
    pub fn git_run_env_confirmed(
        &self,
        envs: &[(&str, &str)],
        args: &[&str],
        policy: &crate::git_run::GitPolicy,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> crate::git_run::GitOutcome {
        if self.is_remote() {
            crate::util::note_core_git_spawn();
            crate::git_spawn_stats::record_at(args, std::panic::Location::caller());
        }
        crate::git_run::run_command_confirmed(&mut self.git_command_env(envs, args), policy, cancel)
    }

    /// Run a GitLoc command with bounded execution and typed outcomes.
    #[track_caller]
    pub fn git_run(
        &self,
        args: &[&str],
        policy: &crate::git_run::GitPolicy,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> crate::git_run::GitOutcome {
        if self.is_remote() {
            crate::util::note_core_git_spawn();
            crate::git_spawn_stats::record_at(args, std::panic::Location::caller());
        }
        crate::git_run::run_command(&mut self.git_command(args), policy, cancel)
    }

    /// Read trimmed UTF-8 output with the named 60-second read deadline; empty
    /// success is `Ok("")`, while command and decoding failures remain typed.
    pub fn git_text(&self, args: &[&str]) -> Result<String, crate::git_run::GitTextError> {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        self.git_text_cancellable(args, &cancel)
    }

    /// Read UTF-8 output with the named 60-second read deadline, preserving it
    /// verbatim (leading and trailing whitespace included); empty success is
    /// `Ok("")`, while command and decoding failures remain typed.
    pub fn git_text_untrimmed(
        &self,
        args: &[&str],
    ) -> Result<String, crate::git_run::GitTextError> {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        self.git_text_raw_cancellable(args, &cancel)
    }

    /// [`Self::git_text`] that also observes `cancel`: a set flag stops the
    /// command and reports [`crate::git_run::GitOutcome::Cancelled`].
    pub fn git_text_cancellable(
        &self,
        args: &[&str],
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<String, crate::git_run::GitTextError> {
        self.git_text_raw_cancellable(args, cancel)
            .map(|text| text.trim().to_string())
    }

    /// The shared guarded read behind [`Self::git_text`] and
    /// [`Self::git_text_untrimmed`], returning stdout exactly as Git wrote it.
    fn git_text_raw_cancellable(
        &self,
        args: &[&str],
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<String, crate::git_run::GitTextError> {
        let guarded = if self.is_remote() {
            args.to_vec()
        } else {
            let mut guarded = vec![
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "submodule.recurse=false",
            ];
            guarded.extend_from_slice(args);
            if let Some(command_index) = args
                .iter()
                .position(|arg| matches!(*arg, "status" | "diff"))
            {
                let command = args[command_index];
                let cached_diff = command == "diff"
                    && args
                        .iter()
                        .skip(command_index + 1)
                        .take_while(|arg| **arg != "--")
                        .any(|arg| matches!(*arg, "--cached" | "--staged"));
                let policy = if command == "status" {
                    Some("--ignore-submodules=dirty")
                } else if cached_diff {
                    None
                } else {
                    Some("--ignore-submodules=all")
                };
                if let Some(policy) = policy {
                    let end = guarded
                        .iter()
                        .position(|arg| *arg == "--")
                        .unwrap_or(guarded.len());
                    guarded.insert(end, policy);
                }
            }
            guarded
        };
        self.git_run(
            &guarded,
            &crate::git_run::GitPolicy::read(GITLOC_READ_DEADLINE),
            cancel,
        )
        .into_text()
    }

    /// Run a git command that prints exactly one path and return it without
    /// trimming beyond the single line terminator. A local location reads the
    /// bytes losslessly ([`util::git_out_path`]); a remote or provider path
    /// must be UTF-8, because it is passed back over the transport as text.
    pub fn git_out_path(&self, args: &[&str]) -> Result<PathBuf, util::GitPathError> {
        match self {
            GitLoc::Local(p) => util::git_out_path(p, args),
            _ => {
                let cancel = std::sync::atomic::AtomicBool::new(false);
                match self.git_run(
                    args,
                    &crate::git_run::GitPolicy::read(GITLOC_READ_DEADLINE),
                    &cancel,
                ) {
                    crate::git_run::GitOutcome::Ok(bytes) => remote_path_from_bytes(&bytes),
                    crate::git_run::GitOutcome::EmptyOk => Err(util::GitPathError::Empty),
                    other => Err(util::GitPathError::Git(other)),
                }
            }
        }
    }

    /// `git remote get-url origin`, trimmed; `None` when unset or unreadable.
    /// A local worktree answers from a memo keyed on every config input (see
    /// [`crate::git_memo::origin_url`]) instead of forking git per call; remote
    /// and provider locs always ask the far side.
    pub fn origin_url(&self) -> Option<String> {
        const ARGS: &[&str] = &["remote", "get-url", "origin"];
        match self {
            GitLoc::Local(p) => crate::git_memo::origin_url(p, || {
                let cancel = std::sync::atomic::AtomicBool::new(false);
                origin_url_from_outcome(self.git_run(
                    ARGS,
                    &crate::git_run::GitPolicy::read(GITLOC_READ_DEADLINE),
                    &cancel,
                ))
            }),
            _ => self.git_out(ARGS),
        }
    }
}

/// Whether `path`, resolved lexically, still names something below its root:
/// `//`, `/.`, `/a/..`, `.` and `..` all collapse to the root or the remote
/// login directory and must never reach `rm -rf` (BusyBox `rm` has no
/// `--preserve-root`).
fn names_a_directory_below_root(path: &str) -> bool {
    let mut depth = 0usize;
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => depth = depth.saturating_sub(1),
            _ => depth += 1,
        }
    }
    depth > 0
}

/// Body of `trash_checkout_script`; expects `checkout`, `repo` and `leaf`.
///
/// Only the host knows its `$HOME`, so the seed root is checked there, and a
/// symlinked seed or repo directory is refused because it could redirect the
/// delete. The trash directory is a sibling so the rename stays on one
/// filesystem. The delete ignores SIGHUP and holds none of the ssh session's
/// stdio, so the session ends without waiting for it.
const TRASH_CHECKOUT_BODY: &str = r#"
h=$HOME
while [ "$h" != / ] && [ "${h%/}" != "$h" ]; do h=${h%/}; done
case $h in
  /) seed=/thegn-worktrees ;;
  /*) seed=$h/thegn-worktrees ;;
  *) seed= ;;
esac
if [ -z "$seed" ] || [ "$checkout" != "$seed/$repo/$leaf" ] || [ -L "$seed" ] || [ -L "$seed/$repo" ]; then
  echo "refused: $checkout is outside the thegn seed root on this host" >&2
  exit 3
fi
[ -d "$seed/$repo" ] || exit 0
cd -P -- "$seed/$repo" || exit 1
[ -e "./$leaf" ] || [ -L "./$leaf" ] || exit 0
trash=$(mktemp -d ./.thegn-trash.XXXXXX) || exit 1
mv -- "./$leaf" "$trash/checkout" || { rmdir -- "$trash"; exit 1; }
( trap '' HUP; rm -rf -- "$trash" & ) </dev/null >/dev/null 2>&1
"#;

/// The script that renames the seeded ssh checkout at `path` to trash and
/// deletes it detached. `Err`, before anything is sent to the host, when `path`
/// cannot be `<home>/thegn-worktrees/<repo>/<leaf>`.
fn trash_checkout_script(path: &str) -> Result<String, String> {
    let named = |name: &str| !matches!(name, "" | "." | "..");
    let (repo, leaf) = path
        .rsplit_once('/')
        .and_then(|(parent, leaf)| {
            let (seed, repo) = parent.rsplit_once('/')?;
            let seeded = seed.starts_with('/') && seed.ends_with("/thegn-worktrees");
            (seeded && named(repo) && named(leaf)).then_some((repo, leaf))
        })
        .ok_or_else(|| {
            format!("remote checkout {path} is outside the thegn seed root; left in place")
        })?;
    Ok(format!(
        "checkout={}; repo={}; leaf={}{TRASH_CHECKOUT_BODY}",
        util::sh_quote(path),
        util::sh_quote(repo),
        util::sh_quote(leaf)
    ))
}

fn run_remote_cleanup(mut command: Command, deadline: Duration) -> Result<(), String> {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let policy = crate::git_run::GitPolicy {
        deadline,
        stdout_cap: 1024,
        stderr_tail: 1024,
        empty_ok: true,
    };
    match crate::git_run::run_command(&mut command, &policy, &cancel) {
        outcome if outcome.is_success() => Ok(()),
        crate::git_run::GitOutcome::Timeout => Err(format!(
            "remote worktree cleanup timed out after {}s",
            deadline.as_secs_f32()
        )),
        outcome => Err(format!("remote worktree cleanup failed: {outcome}")),
    }
}

/// Map a bounded `git remote get-url origin` outcome to the memo contract of
/// [`crate::git_memo::origin_url`]: `(url, cacheable)`. A spawn, supervision,
/// timeout or cancellation failure is transient and never memoised, so the
/// next call retries; a git answer (including "no such remote") is memoised.
fn origin_url_from_outcome(outcome: crate::git_run::GitOutcome) -> (Option<String>, bool) {
    use crate::git_run::GitOutcome;
    match outcome {
        GitOutcome::Ok(bytes) => {
            let url = String::from_utf8_lossy(&bytes).trim().to_string();
            ((!url.is_empty()).then_some(url), true)
        }
        GitOutcome::Spawn(_)
        | GitOutcome::Supervise(_)
        | GitOutcome::Timeout
        | GitOutcome::Cancelled => (None, false),
        GitOutcome::EmptyOk
        | GitOutcome::EmptyRefused
        | GitOutcome::Exit { .. }
        | GitOutcome::OutputLimit(_) => (None, true),
    }
}

/// Decode one path printed by git on a remote or provider location: exactly
/// one line terminator is stripped, and the rest must be valid UTF-8 because
/// it is passed back over the transport as text.
fn remote_path_from_bytes(bytes: &[u8]) -> Result<PathBuf, util::GitPathError> {
    let body = util::path_bytes_from_output(bytes)?;
    std::str::from_utf8(body)
        .map(PathBuf::from)
        .map_err(|_| util::GitPathError::UnsupportedRemotePath)
}

/// Decode one `rev-parse --git-path` result. Unlike the general path decoder,
/// this accepts embedded newlines because Git emits the path followed by one
/// final line terminator, and a directory component may itself contain `\n`.
fn git_path_from_single_output(bytes: &[u8], remote: bool) -> Result<PathBuf, util::GitPathError> {
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let body = if body.len() != bytes.len() {
        body.strip_suffix(b"\r").unwrap_or(body)
    } else {
        body
    };
    if body.is_empty() {
        return Err(util::GitPathError::Empty);
    }
    if body.contains(&0) {
        return Err(util::GitPathError::Malformed);
    }
    if remote {
        std::str::from_utf8(body)
            .map(PathBuf::from)
            .map_err(|_| util::GitPathError::UnsupportedRemotePath)
    } else {
        util::path_from_git_bytes(body).ok_or(util::GitPathError::Malformed)
    }
}

/// Join paths emitted by a remote Git process using POSIX separators even when
/// the client itself runs on Windows.
fn remote_join_path(base: &str, child: &str) -> PathBuf {
    PathBuf::from(format!(
        "{}/{}",
        base.trim_end_matches('/'),
        child.trim_start_matches('/')
    ))
}

/// A fresh sibling of `path` for an atomic local replace: pid plus a
/// per-process nonce, built on the OS string so a non-UTF-8 path stays exact.
fn git_path_write_temporary(path: &Path) -> PathBuf {
    let nonce = GIT_PATH_WRITE_NONCE.fetch_add(1, Ordering::Relaxed);
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".thegn-tmp.{}.{}", std::process::id(), nonce));
    PathBuf::from(name)
}

fn checked_ssh_destination(host: &str) -> Result<&str, String> {
    if host.is_empty() {
        return Err("SSH destination is empty; refusing terminal launch".into());
    }
    if host.starts_with('-') {
        return Err("SSH destination may not start with '-'; refusing terminal launch".into());
    }
    if host
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(
            "SSH destination contains whitespace or control bytes; refusing terminal launch".into(),
        );
    }
    Ok(host)
}

/// The idempotent provisioning script for a fresh provider env (8-A.3): clone the
/// repo into the worktree dir on first open, no-op once it's a git repo. Designed
/// to run via [`GitLoc::sh_command`], which already `cd`s into the workdir — so
/// the clone targets `.` (the cwd). The leading `rev-parse` guard makes re-opens
/// cheap and makes this safe to run even after a `data=sync` upload (which lands
/// a `.git`, so the guard skips). When `branch` is set, check it out (creating it
/// if it doesn't exist on the remote). `origin` is the upstream URL.
pub fn provision_repo_script(origin: &str, branch: Option<&str>) -> String {
    provision_repo_script_with_submodules(origin, branch, false)
}

/// As provision_repo_script, optionally initialize direct submodules after
/// the clone/branch checkout. Nested initialization stays disabled until
/// THE-385's closure approval exists. The command is only emitted when the
/// host has already applied the effective policy and trust decision; this
/// function remains pure and only produces shell-quoted text.
pub fn provision_repo_script_with_submodules(
    origin: &str,
    branch: Option<&str>,
    direct_submodules: bool,
) -> String {
    let oq = util::sh_quote(origin);
    // Already a repo → done. Else clone into the cwd, then settle the branch.
    // Blobless (`--filter=blob:none`): full history, but old file contents are
    // fetched on demand, so a cold sandbox downloads the checkout, not every
    // historical blob. A server without filter support ignores it (full clone).
    let mut s = String::new();
    if let Some(b) = branch.map(str::trim).filter(|b| !b.is_empty()) {
        let bq = util::sh_quote(b);
        write!(
            s,
            "if git rev-parse --git-dir >/dev/null 2>&1; then (git checkout {bq} 2>/dev/null || git checkout -b {bq}); exit $?; fi; git clone --filter=blob:none "
        )
        .expect("writing to String cannot fail");
    } else {
        s.push_str("if git rev-parse --git-dir >/dev/null 2>&1; then exit 0; fi; git clone --filter=blob:none ");
    }
    s.push_str(&oq);
    s.push_str(" .");
    if let Some(b) = branch.map(str::trim).filter(|b| !b.is_empty()) {
        let bq = util::sh_quote(b);
        write!(
            s,
            " && (git checkout {bq} 2>/dev/null || git checkout -b {bq})"
        )
        .expect("writing to String cannot fail");
    }
    if direct_submodules {
        s.push_str(" && git -c submodule.recurse=false submodule update --init");
    }
    s
}

fn tagged_git_path_read_script(path: &str) -> String {
    let quoted = util::sh_quote(path);
    format!(
        "if [ -e {quoted} ] || [ -L {quoted} ]; then printf P; exec cat -- {quoted}; else printf A; fi"
    )
}

fn tagged_git_path_read_ssh_command(path: &str) -> String {
    let script = tagged_git_path_read_script(path);
    format!("sh -c {}", util::sh_quote(&script))
}

fn tagged_git_path_presence_script(path: &str) -> String {
    let quoted = util::sh_quote(path);
    format!("if [ -e {quoted} ] || [ -L {quoted} ]; then printf P; else printf A; fi")
}

fn tagged_git_path_presence_ssh_command(path: &str) -> String {
    let script = tagged_git_path_presence_script(path);
    format!("sh -c {}", util::sh_quote(&script))
}

fn atomic_git_path_write_script(path: &str) -> String {
    let quoted = util::sh_quote(path);
    format!(
        "set -C; umask 077; p={quoted}; t=\"$p.thegn-tmp.$$\"; \
         [ ! -L \"$p\" ] && [ ! -d \"$p\" ] || exit 1; \
         created=0; trap 'if [ \"$created\" = 1 ]; then rm -f -- \"$t\"; fi' 0; \
         trap 'exit 1' HUP INT TERM; : > \"$t\" || exit 1; created=1; \
         set +C; cat > \"$t\" && mv -f -- \"$t\" \"$p\""
    )
}

fn atomic_git_path_write_ssh_command(path: &str) -> String {
    let script = atomic_git_path_write_script(path);
    format!("sh -c {}", util::sh_quote(&script))
}

fn exclusive_git_path_write_script(path: &str) -> String {
    let quoted = util::sh_quote(path);
    format!(
        "set -C; umask 077; p={quoted}; [ ! -e \"$p\" ] && [ ! -L \"$p\" ] || exit 73; cat > \"$p\""
    )
}

fn exclusive_git_path_write_ssh_command(path: &str) -> String {
    let script = exclusive_git_path_write_script(path);
    format!("sh -c {}", util::sh_quote(&script))
}

fn cas_git_path_write_script(
    path: &str,
    expected_len: usize,
    lock_path: &str,
    wait_secs: u64,
) -> String {
    let quoted = util::sh_quote(path);
    let lock = util::sh_quote(lock_path);
    format!(
        "set -C; umask 077; l={lock}; command -v flock >/dev/null 2>&1 || exit 44; [ ! -L \"$l\" ] || exit 44; exec 9>>\"$l\" || exit 44; [ ! -L \"$l\" ] && [ \"$l\" -ef /dev/fd/9 ] || exit 44; flock -w {wait_secs} 9 || exit 43; p={quoted}; e=\"$p.thegn-cas.$$\"; t=\"$p.thegn-tmp.$$\"; \
         [ ! -L \"$p\" ] && [ ! -d \"$p\" ] && [ -e \"$p\" ] || exit 1; \
         ce=0; ct=0; trap 'if [ \"$ce\" = 1 ]; then rm -f -- \"$e\"; fi; if [ \"$ct\" = 1 ]; then rm -f -- \"$t\"; fi' 0; \
         trap 'exit 1' HUP INT TERM; : > \"$e\" || exit 1; ce=1; : > \"$t\" || exit 1; ct=1; \
         set +C; dd bs=1 count={expected_len} 2>/dev/null > \"$e\" || exit 1; \
         [ \"$(wc -c < \"$e\")\" -eq {expected_len} ] || exit 1; cat > \"$t\" || exit 1; \
         cmp -s -- \"$e\" \"$p\"; cmp_status=$?; \
         if [ \"$cmp_status\" -eq 1 ]; then exit 42; fi; \
         [ \"$cmp_status\" -eq 0 ] || exit 1; mv -f -- \"$t\" \"$p\""
    )
}

fn cas_git_path_write_ssh_command(
    path: &str,
    expected_len: usize,
    lock_path: &str,
    wait_secs: u64,
) -> String {
    let script = cas_git_path_write_script(path, expected_len, lock_path, wait_secs);
    format!("sh -c {}", util::sh_quote(&script))
}

/// Capture a tagged remote git-path read with a strict payload limit. On every
/// read/limit failure the child is killed when possible and waited before the
/// error is returned, so a stalled transport cannot leave a child behind.
fn read_tagged_bounded(
    mut command: Command,
    rel: &str,
    limit: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    use std::process::Stdio;

    let capture_limit = limit
        .checked_add(2)
        .ok_or_else(|| std::io::Error::other("git path read limit is too large"))?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    let Some(stdout) = child.stdout.take() else {
        reap_child(&mut child);
        return Err(std::io::Error::other("git path reader has no stdout pipe"));
    };
    let mut bytes = Vec::new();
    let read_result = stdout.take(capture_limit as u64).read_to_end(&mut bytes);
    if let Err(error) = read_result {
        reap_child(&mut child);
        return Err(error);
    }
    if bytes.len() > limit.saturating_add(1) {
        reap_child(&mut child);
        return Err(std::io::Error::other(format!(
            "git path {rel:?} exceeds {limit} bytes"
        )));
    }
    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => {
            reap_child(&mut child);
            return Err(error);
        }
    };
    tagged_git_path_read_result(
        rel,
        std::process::Output {
            status,
            stdout: bytes,
            stderr: Vec::new(),
        },
    )
}

/// Write `chunks` to a git-path writer's stdin, close it, and wait for the
/// writer to exit.
///
/// The writer scripts refuse before reading stdin (an existing entry, a held
/// or missing lock, a symlink target): they exit with a status code the
/// caller maps to a precise error. A payload larger than the pipe buffer then
/// fails the write with `BrokenPipe`, so the exit status, not the pipe error,
/// is the answer; a writer that closed stdin yet exited successfully cannot
/// have stored the payload, so the pipe error stands. The wait for that exit
/// is bounded: a writer that stalls after closing stdin is killed and reaped
/// rather than holding the caller forever.
fn feed_stdin_and_wait(
    child: &mut std::process::Child,
    chunks: &[&[u8]],
) -> std::io::Result<std::process::ExitStatus> {
    let write_result = match child.stdin.take() {
        Some(mut sink) => chunks
            .iter()
            .try_for_each(|chunk| std::io::Write::write_all(&mut sink, chunk)),
        None => Err(std::io::Error::other("git path writer has no stdin pipe")),
    };
    match write_result {
        Ok(()) => match child.wait() {
            Ok(status) => Ok(status),
            Err(error) => {
                reap_child(child);
                Err(error)
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
            wait_for_writer_after_broken_pipe(child, error)
        }
        Err(error) => {
            reap_child(child);
            Err(error)
        }
    }
}

/// Wait out a short grace period for a writer whose stdin closed to report its
/// refusal status, then kill and reap it if it is still alive. The broken-pipe
/// error is returned when the writer never exits, or exits successfully after
/// closing stdin without storing the payload.
fn wait_for_writer_after_broken_pipe(
    child: &mut std::process::Child,
    pipe_error: std::io::Error,
) -> std::io::Result<std::process::ExitStatus> {
    let deadline = std::time::Instant::now() + GIT_PATH_WRITER_EOF_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Err(pipe_error),
            Ok(Some(status)) => return Ok(status),
            Ok(None) if std::time::Instant::now() >= deadline => {
                reap_child(child);
                return Err(pipe_error);
            }
            Ok(None) => std::thread::sleep(GIT_PATH_WRITER_POLL),
            Err(error) => {
                reap_child(child);
                return Err(error);
            }
        }
    }
}

fn reap_child(child: &mut std::process::Child) {
    if let Err(error) = child.kill() {
        tracing::debug!(target: "thegn::remote", %error, "could not kill git path reader");
    }
    if let Err(error) = child.wait() {
        tracing::debug!(target: "thegn::remote", %error, "could not reap git path reader");
    }
}

fn tagged_git_path_read_result(
    rel: &str,
    output: std::process::Output,
) -> std::io::Result<Option<Vec<u8>>> {
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "read git path {rel:?} failed with exit status {}",
            output.status
        )));
    }
    match output.stdout.split_first() {
        Some((&b'A', [])) => Ok(None),
        Some((&b'P', bytes)) => Ok(Some(bytes.to_vec())),
        _ => Err(std::io::Error::other(format!(
            "read git path {rel:?} returned an invalid presence tag"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_path_prelude_is_one_line_with_homebrew_and_nix() {
        assert!(!REMOTE_PATH_PRELUDE.contains('\n'));
        assert!(REMOTE_PATH_PRELUDE.ends_with("; "));
        assert!(REMOTE_PATH_PRELUDE.contains("/opt/homebrew/bin"));
        assert!(REMOTE_PATH_PRELUDE.contains("/usr/local/bin"));
        assert!(REMOTE_PATH_PRELUDE.contains("/opt/podman/bin"));
        assert!(REMOTE_PATH_PRELUDE.contains("$HOME/.nix-profile/bin"));
        assert!(REMOTE_PATH_PRELUDE.contains("/etc/profiles/per-user/$USER/bin"));
        assert!(REMOTE_PATH_PRELUDE.contains("$HOME/.cargo/bin"));
        assert_eq!(
            REMOTE_PATH_PRELUDE,
            format!("PATH=\"{REMOTE_PATH_DIRS}\"; export PATH; ")
        );
    }

    fn decode_ssh_wrapper(command: &str) -> String {
        use base64::Engine as _;

        const PREFIX: &str = "/bin/sh -c 'if decoded=$(printf %s ";
        let payload = command
            .strip_prefix(PREFIX)
            .and_then(|body| {
                body.split_once(" | base64 -d 2>/dev/null)")
                    .map(|parts| parts.0)
            })
            .expect("fixed SSH wrapper");
        String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(payload)
                .expect("decode SSH script"),
        )
        .expect("SSH script is UTF-8")
    }

    use crate::sandbox_backend::HostOs;

    fn short_run() -> PathBuf {
        PathBuf::from("/r")
    }

    #[test]
    fn remote_home_failure_includes_ssh_stderr_tail() {
        let error = remote_home_failure(Some(255), "proxyjump failed: connection refused");
        assert!(error.contains("status 255"), "{error}");
        assert!(
            error.contains("proxyjump failed: connection refused"),
            "{error}"
        );
    }

    #[test]
    fn remote_home_failure_strips_remote_control_bytes() {
        let error = remote_home_failure(Some(1), "bad\u{1b}]0;owned\u{7} host\nnext line");
        assert!(!error.contains('\u{1b}'), "{error:?}");
        assert!(!error.contains('\u{7}'), "{error:?}");
        assert!(error.contains("next line"), "{error:?}");
    }

    #[test]
    fn remote_home_refuses_relative_or_control_byte_answers() {
        assert_eq!(
            remote_home_from_stdout(b"/home/dev\n"),
            Ok("/home/dev".into())
        );
        assert_eq!(
            remote_home_from_stdout(b"/home/dev"),
            Ok("/home/dev".into())
        );
        assert!(remote_home_from_stdout(b"  \n").is_err());
        for hostile in [
            &b"relative/home"[..],
            &b"."[..],
            &b" /home/dev"[..],
            &b"/home/dev\t"[..],
            &b"/home/\xff"[..],
            &b"/home/dev\r\n"[..],
            &b"/home/dev\n\n"[..],
            &b"/home/\x1b[2Jdev"[..],
            &b"/home/dev\nWarning: injected"[..],
        ] {
            assert!(
                remote_home_from_stdout(hostile).is_err(),
                "{:?} must be refused",
                String::from_utf8_lossy(hostile)
            );
        }
    }

    #[cfg(unix)]
    fn fake_ssh(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake ssh");
        let mut permissions = std::fs::metadata(&path)
            .expect("read fake ssh metadata")
            .permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&path, permissions).expect("make fake ssh executable");
        path
    }

    #[cfg(unix)]
    #[test]
    fn remote_home_probe_is_bounded_in_output_and_time() {
        let temp = tempfile::tempdir().expect("create fake ssh fixture");
        let target = SshTarget::plain("user@example-host".into(), 22, false);

        let endless = fake_ssh(
            temp.path(),
            "ssh-endless",
            "while :; do printf /home/dev; done",
        );
        let error = remote_home_probe(&target, endless.as_os_str(), Duration::from_secs(20))
            .expect_err("an endless $HOME answer must be cut off");
        assert!(error.contains("more than"), "{error}");

        let hung = fake_ssh(temp.path(), "ssh-hung", "sleep 30");
        let started = std::time::Instant::now();
        let error = remote_home_probe(&target, hung.as_os_str(), Duration::from_millis(200))
            .expect_err("a remote that never answers must time out");
        assert!(error.contains("did not report"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );

        let ok = fake_ssh(temp.path(), "ssh-ok", "printf /home/dev");
        assert_eq!(
            remote_home_probe(&target, ok.as_os_str(), Duration::from_secs(20)),
            Ok("/home/dev".to_string())
        );

        let failed = fake_ssh(temp.path(), "ssh-failed", "echo denied >&2; exit 255");
        let error =
            remote_home_probe(&target, failed.as_os_str(), Duration::from_secs(20)).unwrap_err();
        assert!(
            error.contains("status 255") && error.contains("denied"),
            "{error}"
        );

        let log = temp.path().join("argv");
        let argv_body = format!(
            "for arg in \"$@\"; do printf '%s\\n' \"$arg\"; done > {}\nprintf /home/dev",
            util::sh_quote(&log.to_string_lossy())
        );
        let recording = fake_ssh(temp.path(), "ssh-recording", &argv_body);
        let hostile = SshTarget::plain("-oProxyCommand=touch /tmp/thegn-pwned".into(), 22, false);
        assert_eq!(
            remote_home_probe(&hostile, recording.as_os_str(), Duration::from_secs(20)),
            Ok("/home/dev".to_string())
        );
        let recorded = std::fs::read_to_string(&log).expect("read recorded ssh argv");
        let args: Vec<&str> = recorded.lines().collect();
        let hostile = "-oProxyCommand=touch /tmp/thegn-pwned";
        let host_at = args
            .iter()
            .position(|arg| *arg == hostile)
            .expect("host in recorded argv");
        assert!(host_at > 0 && args[host_at - 1] == "--", "{args:?}");
    }

    #[test]
    fn control_plane_ssh_ends_options_before_a_hostile_recorded_host() {
        let hostile = "-oProxyCommand=touch /tmp/thegn-pwned";
        let location = GitLoc::remote_db_string(hostile, 22, false, "/r/wt");
        let loc = GitLoc::from_db("/r/wt", Some(&location));
        for cmd in [
            loc.git_command(&["status"]),
            loc.gh_command(&["pr", "view"]),
            loc.sh_command("true"),
        ] {
            let args: Vec<String> = cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let host_at = args.iter().position(|a| a == hostile).unwrap();
            assert!(
                host_at > 0 && args[host_at - 1] == "--",
                "host must follow `--`: {args:?}"
            );
        }
    }

    /// A mux key with every ssh knob unset.
    fn key(host: &str, port: u16) -> MuxKey<'_> {
        MuxKey {
            host,
            port,
            ssh_config: None,
            identity: None,
            jump_host: None,
            extra_args: &[],
        }
    }

    #[test]
    fn jump_host_disables_destination_only_control_socket() {
        let mut target = SshTarget::plain("user@127.0.0.1".into(), 60022, false);
        target.jump_host = Some("user@mac".into());
        let args = target.ssh_base(true).join(" ");
        assert!(args.contains("ControlPath=none"), "{args}");
        assert!(args.contains("-J user@mac"), "{args}");
    }

    #[test]
    fn ssh_base_has_keepalives_and_multiplexing() {
        // A real (short) run dir: the Auto arm creates it once.
        let dir = tempfile::tempdir().unwrap();
        let mux = control_mux_on(HostOs::Linux, dir.path(), &key("u@h", 22));
        assert!(matches!(mux, ControlMux::Auto { .. }), "{mux:?}");
        let joined = ssh_base_with(22, false, true, &mux).join(" ");
        // Keepalives (the flaky-link hardening) ride every control-plane ssh.
        assert!(joined.contains("-o ServerAliveInterval="), "{joined}");
        assert!(joined.contains("-o ServerAliveCountMax="), "{joined}");
        assert!(joined.contains("-o TCPKeepAlive=yes"), "{joined}");
        // The historical contract holds.
        assert!(joined.contains("-o BatchMode=yes"), "{joined}");
        assert!(joined.contains("-o ConnectTimeout="), "{joined}");
        assert!(joined.contains("-o ControlMaster=auto"), "{joined}");
        assert!(joined.contains("-o ControlPersist="), "{joined}");
        assert!(joined.contains("ControlPath="), "{joined}");
        // A literal path: ssh has nothing to expand after reading its config.
        assert!(!joined.contains('%'), "{joined}");
    }

    #[test]
    fn no_host_wrapper_is_off() {
        let joined = ssh_base(22, false, true).join(" ");
        assert!(joined.contains("-o ServerAliveInterval="), "{joined}");
        assert!(joined.contains("-o BatchMode=yes"), "{joined}");
        assert!(joined.contains("-o ControlMaster=no"), "{joined}");
        assert!(joined.contains("-o ControlPath=none"), "{joined}");
        assert!(!joined.contains("ControlMaster=auto"), "{joined}");
        assert!(!joined.contains("ControlPersist="), "{joined}");
    }

    #[test]
    fn windows_mux_off_and_no_colon_path() {
        let mux = control_mux_on(HostOs::Windows, &short_run(), &key("u@h", 22));
        assert_eq!(mux, ControlMux::Off(MuxOffReason::WindowsOpenSsh));
        let joined = ssh_base_with(22, false, true, &mux).join(" ");
        assert!(joined.contains("-o ControlMaster=no"), "{joined}");
        assert!(joined.contains("-o ControlPath=none"), "{joined}");
    }

    #[test]
    fn long_run_dir_disables_mux() {
        // A 94-byte socket path: over the 84-byte budget.
        let run = PathBuf::from(format!("/{}", "d".repeat(72)));
        let mux = control_mux_on(HostOs::Linux, &run, &key("user@host", 22));
        assert_eq!(mux, ControlMux::Off(MuxOffReason::PathTooLong));
        let joined = mux_args(&mux, 300).join(" ");
        assert!(joined.contains("ControlMaster=no"), "{joined}");
        // A path of exactly the budget still multiplexes.
        // `/` + dirs + `/` + a 20-byte socket name.
        let exact = PathBuf::from(format!("/{}", "d".repeat(SUN_PATH_BUDGET - 1 - 1 - 20)));
        let mux = control_mux_on(HostOs::MacOs, &exact, &key("user@host", 22));
        let ControlMux::Auto { path } = mux else {
            panic!("{mux:?}");
        };
        assert_eq!(path.as_os_str().len(), SUN_PATH_BUDGET);
        // One byte more does not.
        let over = PathBuf::from(format!("/{}", "d".repeat(SUN_PATH_BUDGET - 1 - 20)));
        assert_eq!(
            control_mux_on(HostOs::MacOs, &over, &key("user@host", 22)),
            ControlMux::Off(MuxOffReason::PathTooLong)
        );
    }

    #[test]
    fn short_path_uses_literal_hashed_path() {
        let mux = control_mux_on(HostOs::Linux, &short_run(), &key("u@h", 2222));
        let ControlMux::Auto { path } = &mux else {
            panic!("{mux:?}");
        };
        assert_eq!(path.parent(), Some(Path::new("/r")));
        let joined = mux_args(&mux, 300).join(" ");
        assert!(
            joined.contains(&format!("ControlPath={}", path.display())),
            "{joined}"
        );
        assert!(!joined.contains('%'), "{joined}");
        assert!(joined.contains("ControlPersist=300"), "{joined}");
    }

    #[test]
    fn mux_path_differs_by_identity_and_ssh_config() {
        let extra = ["-o".to_string(), "User=x".to_string()];
        let base = key("u@h", 22);
        let keys = [
            base,
            MuxKey {
                identity: Some("/a"),
                ..base
            },
            MuxKey {
                identity: Some("/b"),
                ..base
            },
            MuxKey {
                ssh_config: Some("/lima/ssh.config"),
                ..base
            },
            MuxKey {
                jump_host: Some("bastion"),
                ..base
            },
            MuxKey {
                extra_args: &extra,
                ..base
            },
            key("u@h", 2222),
            key("v@h", 22),
            key("h", 22),
        ];
        let names: std::collections::BTreeSet<_> = keys.iter().map(control_socket_name).collect();
        assert_eq!(names.len(), keys.len(), "{names:?}");
    }

    #[test]
    fn mux_path_is_stable_for_the_same_target() {
        let target = || SshTarget {
            ssh_config: Some("/lima/ssh.config".into()),
            identity: Some("/id".into()),
            extra_args: vec!["-o".into(), "User=x".into()],
            ..SshTarget::plain("u@h".into(), 22, false)
        };
        // Per-session settings do not split the master.
        let forwarding = SshTarget {
            forward_agent: true,
            ..target()
        };
        let name = control_socket_name(&target().mux_key());
        assert_eq!(name, control_socket_name(&forwarding.mux_key()));
        // Pinned: a changed encoding strands every live master.
        assert_eq!(name, "ssh-a66a078fecb877a8");
    }

    #[test]
    fn mux_encoding_is_unambiguous() {
        let base = key("u@h", 22);
        let joined = ["ab".to_string()];
        let split = ["a".to_string(), "b".to_string()];
        assert_ne!(
            control_socket_name(&MuxKey {
                extra_args: &joined,
                ..base
            }),
            control_socket_name(&MuxKey {
                extra_args: &split,
                ..base
            }),
        );
        assert_ne!(
            control_socket_name(&MuxKey {
                identity: Some("x"),
                ..base
            }),
            control_socket_name(&MuxKey {
                ssh_config: Some("x"),
                ..base
            }),
        );
    }

    #[test]
    fn jump_host_key_is_off() {
        // Hygiene and doctor get no socket to probe for a jump route.
        let jump = MuxKey {
            jump_host: Some("bastion"),
            ..key("u@h", 22)
        };
        assert_eq!(
            control_mux_on(HostOs::Linux, &short_run(), &jump),
            ControlMux::Off(MuxOffReason::JumpHost)
        );
    }

    #[test]
    fn explicit_control_socket_flag_is_user_managed() {
        let args = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        for words in [
            &["-S", "/s"][..],
            &["-S/s"],
            &["-qS", "/s"],
            &["-i", "/id", "-S", "none"],
        ] {
            assert!(names_control_socket(&args(words)), "{words:?}");
        }
        // Not the flag: another option's value, or an `-o` that ssh ignores
        // because thegn's own ControlPath comes first.
        for words in [
            &["-i", "-S"][..],
            &["-oUser=S"],
            &["-o", "ControlPath=/s"],
            &["--", "-S"],
        ] {
            assert!(!names_control_socket(&args(words)), "{words:?}");
        }
        let extra = args(&["-S", "/s"]);
        let mux = control_mux_on(
            HostOs::Linux,
            &short_run(),
            &MuxKey {
                jump_host: Some("bastion"),
                extra_args: &extra,
                ..key("u@h", 22)
            },
        );
        assert_eq!(mux, ControlMux::Off(MuxOffReason::UserSocket));
        assert!(mux_args(&mux, 300).is_empty());
    }

    #[test]
    fn run_dir_ssh_would_mangle_disables_mux() {
        // ssh splits `-o ControlPath=…` on whitespace and expands `%` tokens,
        // so these run dirs would make every multiplexed ssh call fail.
        for run in [
            "/home/a b/.thegn/run",
            "/r%d",
            "/r\"q",
            "/r'q",
            "/r\\q",
            "/r\tq",
            "/srv//home/user/run",
            "/srv/~/run",
            "/srv/${HOME}/run",
        ] {
            let mux = control_mux_on(HostOs::Linux, Path::new(run), &key("u@h", 22));
            assert_eq!(mux, ControlMux::Off(MuxOffReason::UnsafePath), "{run:?}");
            let joined = mux_args(&mux, 300).join(" ");
            assert!(joined.contains("ControlPath=none"), "{joined}");
        }
        assert!(!MuxOffReason::UnsafePath.as_str().is_empty());
    }

    #[test]
    fn control_path_none_when_off() {
        // Mirrors `control_path`: Some iff the decision is Auto.
        let auto = control_mux_on(HostOs::Linux, &short_run(), &key("u@h", 22));
        let off = control_mux_on(HostOs::Windows, &short_run(), &key("u@h", 22));
        let path_of = |mux: &ControlMux| match mux {
            ControlMux::Auto { path } => Some(path.clone()),
            ControlMux::Off(_) => None,
        };
        let path = path_of(&auto).expect("sharing is on");
        assert_eq!(path.parent(), Some(Path::new("/r")));
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("ssh-") && name.len() == 20, "{name}");
        assert_eq!(path_of(&off), None);
        assert_eq!(
            MuxOffReason::WindowsOpenSsh.as_str(),
            "Win32-OpenSSH has no ControlMaster"
        );
    }

    #[test]
    fn control_path_lives_in_the_run_dir() {
        // On a real host the decision depends on `thegn_dir()`'s length and
        // the OS; when sharing is on, the socket is under the run dir.
        if let Some(p) = control_path(&key("user@build-host-1", 22)) {
            assert_eq!(p.parent(), Some(util::thegn_dir().join("run").as_path()));
        }
    }

    #[test]
    fn ssh_target_base_uses_host_mux() {
        let target = SshTarget::plain("u@h".into(), 22, false);
        let joined = target.ssh_base(true).join(" ");
        // The target goes through the host-aware decision, never `NoHost`.
        let expected = control_mux(&target.mux_key());
        assert_ne!(expected, ControlMux::Off(MuxOffReason::NoHost));
        for arg in mux_args(&expected, 0)
            .iter()
            .filter(|arg| arg.starts_with("Control") && !arg.starts_with("ControlPersist"))
        {
            assert!(joined.contains(arg.as_str()), "{arg} in {joined}");
        }
    }

    #[test]
    fn local_roundtrip() {
        let loc = GitLoc::from_db("/wt/x", None);
        assert!(!loc.is_remote());
        assert_eq!(loc.path(), "/wt/x");
    }

    #[test]
    fn checked_local_read_treats_dangling_symlink_as_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let init = util::git_cmd(dir.path())
            .args(["init", "--quiet"])
            .status()
            .unwrap();
        assert!(init.success());
        let link = dir.path().join(".git/dangling-marker");
        if let Err(error) =
            crate::fsperm::create_symlink(std::path::Path::new("missing-target"), &link, false)
        {
            if cfg!(unix) {
                panic!("symlink fixture: {error}");
            }
            return;
        }

        let loc = GitLoc::Local(dir.path().to_path_buf());
        assert!(loc.read_git_path_checked("dangling-marker").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn local_git_path_io_resolves_a_non_utf8_worktree() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join(std::ffi::OsStr::from_bytes(b"wt-\xff"));
        match std::fs::create_dir(&worktree) {
            Ok(()) => std::fs::remove_dir(&worktree).unwrap(),
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return,
            Err(error) => panic!("unexpected scratch collision: {error}"),
        }
        init_gitloc_fixture(&worktree);
        std::fs::write(worktree.join(".git/BISECT_LOG"), b"bisect\n").unwrap();

        let loc = GitLoc::Local(worktree.clone());
        assert_eq!(
            loc.read_git_path_checked("BISECT_LOG").unwrap().as_deref(),
            Some(&b"bisect\n"[..]),
            "a present gitdir file must not read as absent"
        );
        loc.write_git_path("thegn-marker", b"x").unwrap();
        assert_eq!(
            std::fs::read(worktree.join(".git/thegn-marker")).unwrap(),
            b"x"
        );

        std::fs::write(worktree.join(".git/conditional-marker"), b"before").unwrap();
        let held = util::try_lock_git_mutations(&worktree).unwrap();
        let error = loc
            .write_git_path_if_unchanged_within(
                "conditional-marker",
                b"before",
                b"after",
                Duration::from_millis(10),
            )
            .expect_err("the real non-UTF-8 worktree lock must block the conditional write");
        assert!(error.to_string().contains("git-mutation lock"), "{error}");
        assert_eq!(
            std::fs::read(worktree.join(".git/conditional-marker")).unwrap(),
            b"before"
        );
        drop(held);
        loc.write_git_path_if_unchanged("conditional-marker", b"before", b"after")
            .unwrap();
        assert_eq!(
            std::fs::read(worktree.join(".git/conditional-marker")).unwrap(),
            b"after"
        );
    }

    #[test]
    fn remote_relative_git_paths_keep_posix_marker_and_lock_separators() {
        let marker = remote_join_path("/workspace", ".git/BISECT_LOG");
        let lock = remote_join_path("/repo/common", "thegn-git.lock");
        assert_eq!(marker.to_string_lossy(), "/workspace/.git/BISECT_LOG");
        assert_eq!(lock.to_string_lossy(), "/repo/common/thegn-git.lock");
        let script =
            cas_git_path_write_script(&marker.to_string_lossy(), 0, &lock.to_string_lossy(), 1);
        let p = format!("p={};", util::sh_quote("/workspace/.git/BISECT_LOG"));
        let l = format!("l={};", util::sh_quote("/repo/common/thegn-git.lock"));
        assert!(script.contains(&p), "{script}");
        assert!(script.contains(&l), "{script}");
    }

    #[cfg(unix)]
    #[test]
    fn linked_worktree_git_path_preserves_newline_in_common_repo_path() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("repo\nname");
        let linked = dir.path().join("linked");
        init_gitloc_fixture(&main);
        assert!(
            util::git_cmd(&main)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.test"
                ])
                .args(["commit", "--allow-empty", "-m", "fixture"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            util::git_cmd(&main)
                .args(["worktree", "add", "-q", "--detach"])
                .arg(&linked)
                .arg("HEAD")
                .status()
                .unwrap()
                .success()
        );

        let loc = GitLoc::Local(linked);
        let resolved = loc.resolve_git_path("BISECT_LOG").unwrap();
        assert!(resolved.as_os_str().as_bytes().contains(&b'\n'));
        loc.write_git_path("BISECT_LOG", b"marker\n").unwrap();
        assert_eq!(
            loc.read_git_path_checked("BISECT_LOG").unwrap(),
            Some(b"marker\n".to_vec())
        );
    }

    #[test]
    fn ssh_tagged_read_script_is_explicitly_run_by_posix_shell() {
        let command = tagged_git_path_read_ssh_command("/work tree/marker");
        let script = "if [ -e '/work tree/marker' ] || [ -L '/work tree/marker' ]; then printf P; exec cat -- '/work tree/marker'; else printf A; fi";
        assert_eq!(command, format!("sh -c {}", util::sh_quote(script)));
    }

    #[test]
    fn ssh_atomic_write_script_is_explicitly_run_by_posix_shell() {
        let command = atomic_git_path_write_ssh_command("/work tree/todo");
        let script = "set -C; umask 077; p='/work tree/todo'; t=\"$p.thegn-tmp.$$\"; [ ! -L \"$p\" ] && [ ! -d \"$p\" ] || exit 1; created=0; trap 'if [ \"$created\" = 1 ]; then rm -f -- \"$t\"; fi' 0; trap 'exit 1' HUP INT TERM; : > \"$t\" || exit 1; created=1; set +C; cat > \"$t\" && mv -f -- \"$t\" \"$p\"";
        assert_eq!(command, format!("sh -c {}", util::sh_quote(script)));
    }

    #[test]
    fn ssh_cas_write_script_is_explicitly_run_by_posix_shell() {
        let command = cas_git_path_write_ssh_command(
            "/work tree/todo",
            7,
            "/work tree/.git/thegn-git.lock",
            120,
        );
        let script = "set -C; umask 077; l='/work tree/.git/thegn-git.lock'; command -v flock >/dev/null 2>&1 || exit 44; [ ! -L \"$l\" ] || exit 44; exec 9>>\"$l\" || exit 44; [ ! -L \"$l\" ] && [ \"$l\" -ef /dev/fd/9 ] || exit 44; flock -w 120 9 || exit 43; p='/work tree/todo'; e=\"$p.thegn-cas.$$\"; t=\"$p.thegn-tmp.$$\"; [ ! -L \"$p\" ] && [ ! -d \"$p\" ] && [ -e \"$p\" ] || exit 1; ce=0; ct=0; trap 'if [ \"$ce\" = 1 ]; then rm -f -- \"$e\"; fi; if [ \"$ct\" = 1 ]; then rm -f -- \"$t\"; fi' 0; trap 'exit 1' HUP INT TERM; : > \"$e\" || exit 1; ce=1; : > \"$t\" || exit 1; ct=1; set +C; dd bs=1 count=7 2>/dev/null > \"$e\" || exit 1; [ \"$(wc -c < \"$e\")\" -eq 7 ] || exit 1; cat > \"$t\" || exit 1; cmp -s -- \"$e\" \"$p\"; cmp_status=$?; if [ \"$cmp_status\" -eq 1 ]; then exit 42; fi; [ \"$cmp_status\" -eq 0 ] || exit 1; mv -f -- \"$t\" \"$p\"";
        assert_eq!(command, format!("sh -c {}", util::sh_quote(script)));
    }

    fn provider_repo() -> (tempfile::TempDir, GitLoc) {
        let dir = tempfile::tempdir().unwrap();
        crate::fsperm::restrict_dir_to_owner(dir.path()).unwrap();
        let init = util::git_cmd(dir.path())
            .args(["init", "--quiet"])
            .status()
            .unwrap();
        assert!(init.success());
        let loc = GitLoc::provider(vec!["env".into()], dir.path().to_string_lossy());
        (dir, loc)
    }

    fn flock_available() -> bool {
        Command::new("sh")
            .args(["-c", "command -v flock >/dev/null 2>&1"])
            .status()
            .is_ok_and(|status| status.success())
    }

    fn assert_no_cas_write_temps(gitdir: &Path) {
        let leftovers = std::fs::read_dir(gitdir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.contains(".thegn-tmp.") || name.contains(".thegn-cas.")
            })
            .count();
        assert_eq!(leftovers, 0, "temporary git path files were left behind");
    }

    #[test]
    fn provider_conditional_write_replaces_only_matching_bytes_and_cleans_temps() {
        if !flock_available() {
            return;
        }
        let (dir, loc) = provider_repo();
        let gitdir = dir.path().join(".git");
        let target = gitdir.join("cas-target");
        std::fs::write(&target, b"old").unwrap();
        loc.write_git_path_if_unchanged("cas-target", b"old", b"new value")
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new value");
        assert_no_cas_write_temps(&gitdir);
    }

    #[test]
    fn provider_conditional_write_waits_for_git_mutation_lock() {
        if !flock_available() {
            return;
        }
        let (dir, loc) = provider_repo();
        let gitdir = dir.path().join(".git");
        let target = gitdir.join("cas-target");
        std::fs::write(&target, b"old").unwrap();
        let held = util::try_lock_git_mutations(dir.path()).unwrap();
        let error = loc
            .write_git_path_if_unchanged_within(
                "cas-target",
                b"old",
                b"new",
                Duration::from_secs(1),
            )
            .expect_err("provider CAS must wait for the held mutation lock");
        assert!(error.to_string().contains("git-mutation lock"), "{error}");
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_no_cas_write_temps(&gitdir);
        drop(held);

        loc.write_git_path_if_unchanged_within(
            "cas-target",
            b"old",
            b"new",
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_no_cas_write_temps(&gitdir);
    }

    #[test]
    fn provider_conditional_write_reports_the_held_lock_for_a_payload_over_the_pipe_buffer() {
        if !flock_available() {
            return;
        }
        let (dir, loc) = provider_repo();
        let gitdir = dir.path().join(".git");
        let target = gitdir.join("cas-target-large");
        let expected = vec![b'o'; 512 * 1024];
        std::fs::write(&target, &expected).unwrap();
        let replacement = vec![b'n'; 512 * 1024];
        let held = util::try_lock_git_mutations(dir.path()).unwrap();
        let error = loc
            .write_git_path_if_unchanged_within(
                "cas-target-large",
                &expected,
                &replacement,
                Duration::from_secs(1),
            )
            .expect_err("provider CAS must refuse under the held mutation lock");
        assert!(error.to_string().contains("git-mutation lock"), "{error}");
        assert_eq!(std::fs::read(&target).unwrap(), expected);
        assert_no_cas_write_temps(&gitdir);
        drop(held);
    }

    #[test]
    fn local_conditional_write_waits_for_git_mutation_lock() {
        let (dir, _) = provider_repo();
        let gitdir = dir.path().join(".git");
        let target = gitdir.join("local-lock-target");
        std::fs::write(&target, b"old").unwrap();
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let held = util::try_lock_git_mutations(dir.path()).unwrap();
        let error = loc
            .write_git_path_if_unchanged_within(
                "local-lock-target",
                b"old",
                b"new",
                Duration::from_secs(1),
            )
            .expect_err("local CAS must refuse under the held mutation lock");
        assert!(error.to_string().contains("git-mutation lock"), "{error}");
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_no_cas_write_temps(&gitdir);
        drop(held);

        loc.write_git_path_if_unchanged_within(
            "local-lock-target",
            b"old",
            b"new",
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_no_cas_write_temps(&gitdir);
    }

    #[test]
    fn provider_conditional_write_rejects_stale_bytes_without_changes_or_temps() {
        if !flock_available() {
            return;
        }
        let (dir, loc) = provider_repo();
        let gitdir = dir.path().join(".git");
        let target = gitdir.join("cas-target");
        std::fs::write(&target, b"newer on disk").unwrap();
        let error = loc
            .write_git_path_if_unchanged("cas-target", b"old", b"replacement")
            .expect_err("a stale expected value must be rejected");
        assert!(error.to_string().contains("changed on disk"), "{error}");
        assert_eq!(std::fs::read(&target).unwrap(), b"newer on disk");
        assert_no_cas_write_temps(&gitdir);
    }

    #[test]
    fn provider_conditional_write_rejects_absent_and_symlink_targets() {
        if !flock_available() {
            return;
        }
        let (dir, loc) = provider_repo();
        let gitdir = dir.path().join(".git");
        assert!(
            loc.write_git_path_if_unchanged("absent", b"old", b"replacement")
                .is_err()
        );
        let outside = dir.path().join("outside-cas");
        std::fs::write(&outside, b"protected").unwrap();
        let link = gitdir.join("cas-link");
        crate::fsperm::create_symlink(&outside, &link, false).unwrap();
        assert!(
            loc.write_git_path_if_unchanged("cas-link", b"protected", b"replacement")
                .is_err()
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"protected");
        assert_no_cas_write_temps(&gitdir);
    }

    #[test]
    fn local_conditional_write_replaces_matching_bytes_and_rejects_stale_absent_and_symlink() {
        let (dir, _) = provider_repo();
        let gitdir = dir.path().join(".git");
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let target = gitdir.join("local-cas-target");
        std::fs::write(&target, b"old").unwrap();
        loc.write_git_path_if_unchanged("local-cas-target", b"old", b"replacement")
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"replacement");

        std::fs::write(&target, b"newer on disk").unwrap();
        assert!(
            loc.write_git_path_if_unchanged("local-cas-target", b"old", b"replacement")
                .is_err()
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"newer on disk");
        assert!(
            loc.write_git_path_if_unchanged("local-absent", b"old", b"replacement")
                .is_err()
        );

        let outside = dir.path().join("outside-local-cas");
        std::fs::write(&outside, b"protected").unwrap();
        let link = gitdir.join("local-cas-link");
        crate::fsperm::create_symlink(&outside, &link, false).unwrap();
        assert!(
            loc.write_git_path_if_unchanged("local-cas-link", b"protected", b"replacement")
                .is_err()
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"protected");
        assert_no_cas_write_temps(&gitdir);
    }

    #[test]
    fn provider_checked_read_enforces_limit_and_accepts_exact_limit() {
        let (dir, loc) = provider_repo();
        let gitdir = dir.path().join(".git");
        std::fs::write(gitdir.join("bounded"), b"1234").unwrap();
        assert_eq!(
            loc.read_git_path_checked_limited("bounded", 4).unwrap(),
            Some(b"1234".to_vec())
        );
        std::fs::write(gitdir.join("bounded"), b"12345").unwrap();
        let error = loc
            .read_git_path_checked_limited("bounded", 4)
            .expect_err("an oversized git path must be rejected");
        assert!(error.to_string().contains("exceeds 4 bytes"), "{error}");
    }

    #[test]
    fn oversized_tagged_reader_is_killed_and_reaped() {
        let dir = tempfile::tempdir().unwrap();
        crate::fsperm::restrict_dir_to_owner(dir.path()).unwrap();
        let pid_path = dir.path().join("producer.pid");
        let script = format!(
            "printf '%s' \"$$\" > {}; printf P; exec yes x",
            util::sh_quote(pid_path.to_string_lossy().as_ref())
        );
        let mut command = Command::new("sh");
        command.args(["-c", script.as_str()]);
        let error =
            read_tagged_bounded(command, "oversized", 1).expect_err("oversized producer must fail");
        assert!(error.to_string().contains("exceeds 1 bytes"), "{error}");
        let pid = std::fs::read_to_string(pid_path).unwrap();
        let alive = Command::new("sh")
            .args(["-c", "kill -0 \"$1\"", "sh", pid.trim()])
            .status()
            .unwrap();
        assert!(!alive.success(), "the over-limit child is still alive");
    }

    #[test]
    fn provider_write_atomically_replaces_and_cleans_temporary_file() {
        let (dir, loc) = provider_repo();
        let gitdir = dir.path().join(".git");
        let target = gitdir.join("write-target");
        std::fs::write(&target, b"old").unwrap();
        let mut old_inode = std::fs::File::open(&target).unwrap();
        loc.write_git_path("write-target", b"replacement").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"replacement");
        let mut prior_contents = Vec::new();
        std::io::Read::read_to_end(&mut old_inode, &mut prior_contents).unwrap();
        assert_eq!(
            prior_contents, b"old",
            "replacement must publish a new file instead of truncating the old inode"
        );
        let leftovers = std::fs::read_dir(gitdir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".thegn-tmp."))
            .count();
        assert_eq!(leftovers, 0, "temporary git path file was left behind");
    }

    #[test]
    fn provider_write_refuses_directory_target() {
        let (dir, loc) = provider_repo();
        let target = dir.path().join(".git/write-target");
        std::fs::create_dir(&target).unwrap();

        assert!(loc.write_git_path("write-target", b"replacement").is_err());
        assert!(target.is_dir());
        assert_eq!(std::fs::read_dir(target).unwrap().count(), 0);
    }

    #[test]
    fn local_write_uses_a_fresh_temp_name_when_pid_only_name_exists() {
        let (dir, _) = provider_repo();
        let gitdir = dir.path().join(".git");
        let target = gitdir.join("write-target");
        let stale = gitdir.join(format!("write-target.thegn-tmp.{}", std::process::id()));
        std::fs::write(&stale, b"stale temporary file").unwrap();
        let local = GitLoc::Local(dir.path().to_path_buf());

        local
            .write_git_path("write-target", b"replacement")
            .unwrap();
        assert_eq!(std::fs::read(target).unwrap(), b"replacement");
        assert_eq!(std::fs::read(stale).unwrap(), b"stale temporary file");
    }

    #[test]
    fn provider_and_local_writes_refuse_symlinks_without_touching_target() {
        let (dir, loc) = provider_repo();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, b"protected").unwrap();
        let remote_link = dir.path().join(".git/remote-link");
        crate::fsperm::create_symlink(&outside, &remote_link, false).unwrap();
        assert!(loc.write_git_path("remote-link", b"overwrite").is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"protected");

        let local_link = dir.path().join(".git/local-link");
        crate::fsperm::create_symlink(&outside, &local_link, false).unwrap();
        let local = GitLoc::Local(dir.path().to_path_buf());
        assert!(local.write_git_path("local-link", b"overwrite").is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"protected");
    }

    #[test]
    fn exclusive_git_path_write_refuses_an_existing_regular_file() {
        let (dir, loc) = provider_repo();
        let target = dir.path().join(".git/existing-exclusive");
        std::fs::write(&target, b"planted").unwrap();

        assert!(
            loc.write_git_path_new("existing-exclusive", b"replacement")
                .is_err()
        );
        assert_eq!(std::fs::read(target).unwrap(), b"planted");
    }

    #[test]
    fn exclusive_git_path_write_reports_an_existing_entry_for_a_payload_over_the_pipe_buffer() {
        // The writer refuses before reading stdin; a payload larger than the
        // pipe buffer then fails with EPIPE, which must not mask the refusal
        // status the API maps to AlreadyExists.
        let (dir, loc) = provider_repo();
        let target = dir.path().join(".git/existing-exclusive-large");
        std::fs::write(&target, b"planted").unwrap();
        let payload = vec![b'x'; 1024 * 1024];

        let error = loc
            .write_git_path_new("existing-exclusive-large", &payload)
            .expect_err("an existing entry must be refused");
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists, "{error}");
        assert_eq!(std::fs::read(target).unwrap(), b"planted");
    }

    #[cfg(unix)]
    #[test]
    fn broken_pipe_wait_is_bounded_and_reaps_a_lingering_writer() {
        use std::process::Stdio;
        let mut command = Command::new("sh");
        command
            .args(["-c", "exec 0<&-; exec sleep 30"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn().unwrap();
        let payload = vec![b'x'; 1024 * 1024];

        let started = std::time::Instant::now();
        let error = feed_stdin_and_wait(&mut child, &[payload.as_slice()])
            .expect_err("a writer that lingers after closing stdin must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "broken-pipe wait exceeded its bounded grace: {:?}",
            started.elapsed()
        );
        assert!(
            child.try_wait().unwrap().is_some(),
            "the lingering writer must be killed and reaped"
        );
    }

    #[test]
    fn exclusive_git_path_write_refuses_a_dangling_symlink() {
        let (dir, provider) = provider_repo();
        let provider_link = dir.path().join(".git/provider-dangling");
        let local_link = dir.path().join(".git/local-dangling");
        for link in [&provider_link, &local_link] {
            if let Err(error) =
                crate::fsperm::create_symlink(std::path::Path::new("missing-target"), link, false)
            {
                if cfg!(unix) {
                    panic!("symlink fixture: {error}");
                }
                return;
            }
        }
        let local = GitLoc::Local(dir.path().to_path_buf());
        assert!(
            provider
                .write_git_path_new("provider-dangling", b"x")
                .is_err()
        );
        assert!(local.write_git_path_new("local-dangling", b"x").is_err());
        assert!(
            std::fs::symlink_metadata(provider_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            std::fs::symlink_metadata(local_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn exclusive_git_path_write_creates_owner_only_file() {
        let (dir, loc) = provider_repo();
        let target = dir.path().join(".git/new-exclusive");

        loc.write_git_path_new("new-exclusive", b"prepared todo")
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"prepared todo");
        if let Some(mode) = crate::fsperm::mode_bits(&target).unwrap() {
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn exclusive_git_path_ssh_command_is_explicitly_run_by_posix_shell() {
        let command = exclusive_git_path_write_ssh_command("/work tree/todo");
        let script = "set -C; umask 077; p='/work tree/todo'; [ ! -e \"$p\" ] && [ ! -L \"$p\" ] || exit 73; cat > \"$p\"";
        assert_eq!(command, format!("sh -c {}", util::sh_quote(script)));
    }

    #[test]
    fn interactive_remote_argv_uses_tty_quoted_cwd_and_scrubbed_shell() {
        let ssh = SshTarget::plain("dev@example.test".into(), 2222, false);
        let loc = GitLoc::Remote {
            ssh: ssh.clone(),
            path: "/srv/work tree/it's-here".into(),
        };
        let program = vec!["git".into(), "status".into(), "--short".into()];
        let (argv, cwd) = loc.interactive_argv(&program).unwrap();
        let mut expected = ssh.ssh_base(false);
        expected.extend([
            "-t".into(),
            "dev@example.test".into(),
            "--".into(),
            ssh_remote_command(&util::sh_join(&[
                "/bin/sh".into(),
                "-lc".into(),
                format!(
                    "{} cd {} && exec git status --short",
                    util::GIT_ENV_VARS
                        .iter()
                        .map(|var| format!("unset {var};"))
                        .collect::<Vec<_>>()
                        .join(" "),
                    util::sh_quote("/srv/work tree/it's-here")
                ),
            ])),
        ]);
        assert_eq!(argv, expected);
        assert!(!argv.contains(&"BatchMode=yes".into()));
        assert_eq!(cwd, None);
    }

    #[test]
    fn interactive_remote_argv_refuses_unsafe_ssh_destinations() {
        for host in ["", "-oProxyCommand=touch x", "a b", "host\nname"] {
            let loc = GitLoc::Remote {
                ssh: SshTarget::plain(host.into(), 22, false),
                path: "/w".into(),
            };
            assert!(
                loc.interactive_argv(&["git".into()]).is_err(),
                "unsafe SSH destination should be refused: {host:?}"
            );
        }
    }

    #[test]
    fn interactive_local_missing_directory_and_provider_fail_closed() {
        let missing =
            std::env::temp_dir().join(format!("tg-terminal-missing-{}", std::process::id()));
        assert!(
            GitLoc::Local(missing)
                .interactive_argv(&["git".into()])
                .is_err()
        );
        let provider = GitLoc::Provider {
            control_prefix: vec!["sprite".into(), "exec".into()],
            path: "/workspace".into(),
        };
        assert!(
            provider
                .interactive_argv(&["git".into()])
                .unwrap_err()
                .contains("not supported")
        );
    }

    #[test]
    fn checked_lookup_preserves_database_errors_while_absence_means_local() {
        assert!(matches!(
            GitLoc::from_checked_lookup("/wt/local", Ok(None)).unwrap(),
            GitLoc::Local(path) if path == Path::new("/wt/local")
        ));
        assert!(
            GitLoc::from_checked_lookup("/wt/local", Err("database unavailable".into())).is_err()
        );
        assert!(
            GitLoc::from_checked_lookup("/wt/local", Ok(Some("garbage".into())))
                .unwrap_err()
                .contains("unrecognised worktree location")
        );
        assert!(matches!(
            GitLoc::from_db("/wt/local", None),
            GitLoc::Local(_)
        ));
    }

    #[test]
    fn for_worktree_op_refuses_when_the_state_database_cannot_be_opened() {
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(state.state_home().join("thegn/thegn.db")).unwrap();
        let result = GitLoc::for_worktree_op(Path::new("/wt/x"), "commit");
        assert!(matches!(result, Err(message)
            if message.contains("commit refused")
                && message.contains("/wt/x")
                && message.contains("open worktree location DB")));
    }

    #[test]
    fn for_worktree_op_refuses_an_unrecognised_recorded_location() {
        let _state = crate::testenv::IsolatedState::new();
        let db = crate::db::Db::open().unwrap();
        db.put_worktree("tab", "/repo", "/wt/x", "feat", Some("garbage"), None)
            .unwrap();
        drop(db);
        let result = GitLoc::for_worktree_op(Path::new("/wt/x"), "commit");
        assert!(matches!(result, Err(message)
            if message.contains("commit refused")
                && message.contains("unrecognised worktree location")));
    }

    #[test]
    fn for_worktree_op_treats_an_absent_state_database_as_local_without_creating_it() {
        let _state = crate::testenv::IsolatedState::new();
        let db_path = crate::db::db_path();
        assert!(!db_path.exists());
        assert!(matches!(
            GitLoc::for_worktree_op(Path::new("/wt/x"), "commit"),
            Ok(GitLoc::Local(path)) if path == Path::new("/wt/x")
        ));
        assert!(!db_path.exists());
    }

    #[test]
    fn for_worktree_op_refuses_when_state_database_path_cannot_be_statted() {
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(state.state_home()).unwrap();
        std::fs::write(state.state_home().join("thegn"), "not a directory").unwrap();
        let result = GitLoc::for_worktree_op(Path::new("/wt/x"), "commit");
        assert!(matches!(result, Err(message)
            if message.contains("commit refused")
                && message.contains("stat state DB")));
    }

    #[test]
    fn for_worktree_op_resolves_a_recorded_provider_location() {
        let _state = crate::testenv::IsolatedState::new();
        let db = crate::db::Db::open().unwrap();
        let location = GitLoc::provider_db_string(&["sprite".into(), "exec".into()], "/workspace");
        db.put_worktree("tab", "/repo", "/wt/x", "feat", Some(&location), None)
            .unwrap();
        drop(db);
        assert!(matches!(
            GitLoc::for_worktree_op(Path::new("/wt/x"), "commit"),
            Ok(GitLoc::Provider { path, .. }) if path == "/workspace"
        ));
    }

    #[test]
    fn for_worktree_op_shared_hands_back_the_handle_it_opened() {
        let _state = crate::testenv::IsolatedState::new();
        let location = GitLoc::provider_db_string(&["sprite".into(), "exec".into()], "/workspace");
        {
            let db = crate::db::Db::open().unwrap();
            db.put_worktree("tab", "/repo", "/wt/x", "feat", Some(&location), None)
                .unwrap();
        }
        let opens_before = crate::db_open_stats::total_opens();
        let (loc, db) = GitLoc::for_worktree_op_shared(Path::new("/wt/x"), "pane launch")
            .expect("the recorded location is readable");
        assert!(
            matches!(loc, GitLoc::Provider { path, .. } if path == "/workspace"),
            "the shared variant resolves exactly like the opening one"
        );
        assert_eq!(
            crate::db_open_stats::total_opens() - opens_before,
            1,
            "one open, whose handle the caller reuses"
        );
        let db = db.expect("an existing state DB hands its handle back");
        assert!(matches!(
            GitLoc::for_worktree_op_in(&db, Path::new("/wt/x"), "pane launch"),
            Ok(GitLoc::Provider { path, .. }) if path == "/workspace"
        ));
        assert_eq!(
            crate::db_open_stats::total_opens() - opens_before,
            1,
            "the caller's further reads through the handed-back handle open nothing"
        );
    }

    #[test]
    fn for_worktree_op_shared_reports_no_handle_for_an_absent_state_database() {
        let _state = crate::testenv::IsolatedState::new();
        let db_path = crate::db::db_path();
        assert!(!db_path.exists());
        let (loc, db) = GitLoc::for_worktree_op_shared(Path::new("/wt/x"), "pane launch")
            .expect("an absent state DB means no placement was recorded");
        assert!(matches!(loc, GitLoc::Local(path) if path == Path::new("/wt/x")));
        assert!(
            db.is_none(),
            "nothing was recorded, so there is nothing to read through"
        );
        assert!(!db_path.exists(), "the shared variant never creates the DB");
    }

    #[test]
    fn for_worktree_op_in_refuses_a_read_failure_on_the_callers_handle() {
        // The handle-level mirror of the "cannot be opened" case: the caller's
        // open handle whose read fails refuses exactly like `for_worktree_op`.
        let _state = crate::testenv::IsolatedState::new();
        let db = crate::db::Db::open().unwrap();
        db.conn().execute_batch("DROP TABLE worktrees").unwrap();
        let result = GitLoc::for_worktree_op_in(&db, Path::new("/wt/x"), "commit");
        assert!(matches!(result, Err(message)
            if message.contains("commit refused")
                && message.contains("/wt/x")
                && message.contains("read worktree location")));
    }

    #[test]
    fn for_worktree_op_in_refuses_an_unrecognised_recorded_location() {
        let _state = crate::testenv::IsolatedState::new();
        let db = crate::db::Db::open().unwrap();
        db.put_worktree("tab", "/repo", "/wt/x", "feat", Some("garbage"), None)
            .unwrap();
        let result = GitLoc::for_worktree_op_in(&db, Path::new("/wt/x"), "commit");
        assert!(matches!(result, Err(message)
            if message.contains("commit refused")
                && message.contains("unrecognised worktree location")));
    }

    #[test]
    fn for_worktree_op_in_treats_an_unrecorded_worktree_as_local() {
        let _state = crate::testenv::IsolatedState::new();
        let db = crate::db::Db::open().unwrap();
        assert!(matches!(
            GitLoc::for_worktree_op_in(&db, Path::new("/wt/x"), "commit"),
            Ok(GitLoc::Local(path)) if path == Path::new("/wt/x")
        ));
    }

    #[test]
    fn for_worktree_op_in_resolves_a_recorded_provider_location() {
        let _state = crate::testenv::IsolatedState::new();
        let db = crate::db::Db::open().unwrap();
        let location = GitLoc::provider_db_string(&["sprite".into(), "exec".into()], "/workspace");
        db.put_worktree("tab", "/repo", "/wt/x", "feat", Some(&location), None)
            .unwrap();
        assert!(matches!(
            GitLoc::for_worktree_op_in(&db, Path::new("/wt/x"), "commit"),
            Ok(GitLoc::Provider { path, .. }) if path == "/workspace"
        ));
        // Same answer as the opening variant.
        assert!(matches!(
            GitLoc::for_worktree_op(Path::new("/wt/x"), "commit"),
            Ok(GitLoc::Provider { path, .. }) if path == "/workspace"
        ));
    }

    #[test]
    fn remove_remote_dir_is_safe_on_local_and_guards_dangerous_paths() {
        // A local loc never sshs anything; the caller purges the local dir.
        let dir = std::env::temp_dir().join(format!("tg-rrd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        GitLoc::Local(dir.clone()).remove_remote_dir().unwrap();
        assert!(
            dir.exists(),
            "local loc must NOT be removed by remove_remote_dir"
        );
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        // Guard: an empty / root / ~ remote path must never `rm -rf` — the
        // command is skipped entirely (constructing a Remote with such a path
        // and calling it must not attempt to run anything destructive).
        for p in ["", "/", "~"] {
            let loc = GitLoc::Remote {
                ssh: SshTarget::plain("nobody@127.0.0.1".into(), 1, false),
                path: p.to_string(),
            };
            loc.remove_remote_dir().unwrap(); // returns without spawning ssh
        }
    }

    #[test]
    fn remove_remote_dir_guards_root_spelled_another_way() {
        // `false` as the control prefix: any path that reaches the transport
        // reports a failure, so `Ok` proves the guard skipped the command.
        let loc = |path: &str| GitLoc::Provider {
            control_prefix: vec!["false".into()],
            path: path.into(),
        };
        assert!(
            loc("/workspace").remove_remote_dir().is_err(),
            "an ordinary path must reach the transport"
        );
        for p in [
            "//",
            "/.",
            "/./",
            "/..",
            "/workspace/..",
            "///.//",
            ".",
            "./",
            "..",
        ] {
            loc(p)
                .remove_remote_dir()
                .unwrap_or_else(|error| panic!("{p:?} reached `rm -rf`: {error}"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn remove_remote_dir_preserves_trailing_space_in_recorded_path() {
        let dir = tempfile::tempdir().unwrap();
        let sibling = dir.path().join("checkout");
        let recorded = dir.path().join("checkout ");
        std::fs::create_dir(&sibling).unwrap();
        std::fs::create_dir(&recorded).unwrap();
        // The provider seam runs the generated command locally. Forward the
        // appended `/bin/sh -lc <script>` arguments to execute that script.
        let loc = GitLoc::Provider {
            control_prefix: vec![
                "/bin/sh".into(),
                "-c".into(),
                "exec \"$0\" \"$1\" \"$2\"".into(),
            ],
            path: recorded.to_string_lossy().into_owned(),
        };

        loc.remove_remote_dir().unwrap();
        assert!(sibling.is_dir(), "the unspaced sibling must remain");
        assert!(
            !recorded.exists(),
            "the exact recorded path must be removed"
        );
    }

    /// Run the ssh trash script locally, as the host would, with `home` as its
    /// `$HOME` and `path_env` as its `PATH`.
    #[cfg(unix)]
    fn run_trash_script(home: &Path, path_env: &str, checkout: &Path) -> std::process::Output {
        let script = trash_checkout_script(checkout.to_str().unwrap()).unwrap();
        Command::new("sh")
            .args(["-c", &script])
            .envs(crate::testenv::state_env_all(home))
            .env("PATH", path_env)
            .output()
            .unwrap()
    }

    /// THE-4669: the rename is synchronous and the delete is not, so a slow
    /// `rm` neither holds the caller nor leaves the original path behind.
    #[cfg(unix)]
    #[test]
    fn trashed_checkout_is_gone_at_once_and_deleted_later() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let repo = home.join("thegn-worktrees/app");
        let checkout = repo.join("feat-0123abcd");
        let sibling = repo.join("other-0123abcd");
        std::fs::create_dir_all(checkout.join("target")).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        // An `rm` that blocks until the gate exists (or the fixture is dropped).
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let gate = root.path().join("gate");
        let slow_rm = bin.join("rm");
        let real_rm = util::which_path("rm").unwrap();
        std::fs::write(
            &slow_rm,
            format!(
                "#!/bin/sh\nwhile [ -d {} ] && [ ! -e {} ]; do sleep 0.05; done\nexec {} \"$@\"\n",
                util::sh_quote(home.to_str().unwrap()),
                util::sh_quote(gate.to_str().unwrap()),
                util::sh_quote(&real_rm),
            ),
        )
        .unwrap();
        crate::fsperm::make_executable_for_test(&slow_rm).unwrap();
        let path_env = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let entries = || std::fs::read_dir(&repo).unwrap().count();

        // Returning at all proves the script did not wait for the gated `rm`.
        let output = run_trash_script(&home, &path_env, &checkout);
        assert!(output.status.success(), "{output:?}");
        assert!(!checkout.exists(), "the original path must be gone");
        assert_eq!(entries(), 2, "the trash waits next to the sibling");

        std::fs::write(&gate, "").unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(20);
        while entries() > 1 {
            assert!(
                std::time::Instant::now() < until,
                "the trash was not removed"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(sibling.is_dir(), "a sibling checkout must remain");

        let again = run_trash_script(&home, &path_env, &checkout);
        assert!(again.status.success(), "an absent checkout is not an error");
    }

    #[cfg(unix)]
    #[test]
    fn trash_refuses_checkouts_outside_the_seed_root() {
        // Wrong shape: refused before anything reaches the transport.
        for path in [
            "/srv/repo",
            "/home/u/thegn-worktrees/slug",
            "/home/u/thegn-worktrees/app/..",
            "/home/u/thegn-worktrees/app/",
            "/home/u/thegn-worktrees/../x",
            "thegn-worktrees/app/feat",
        ] {
            let loc = GitLoc::Remote {
                ssh: SshTarget::plain("nobody@127.0.0.1".into(), 1, false),
                path: path.to_string(),
            };
            let error = loc.remove_remote_dir().expect_err(path);
            assert!(error.contains("outside the thegn seed root"), "{error}");
        }

        // Right shape, but not under this host's `$HOME`, or reached through a
        // symlinked repo directory: refused on the host.
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let foreign = root.path().join("other/thegn-worktrees/app/feat");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::create_dir_all(home.join("thegn-worktrees")).unwrap();
        let linked_repo = home.join("thegn-worktrees/app");
        std::os::unix::fs::symlink(foreign.parent().unwrap(), &linked_repo).unwrap();
        let path_env = std::env::var("PATH").unwrap();
        for checkout in [foreign.clone(), linked_repo.join("feat")] {
            let output = run_trash_script(&home, &path_env, &checkout);
            assert_eq!(output.status.code(), Some(3), "{output:?}");
            assert!(foreign.is_dir(), "{} was removed", checkout.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn hung_remote_cleanup_returns_at_its_deadline() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30"]);
        let started = std::time::Instant::now();
        let error = run_remote_cleanup(command, Duration::from_millis(100))
            .expect_err("a hung remote cleanup must time out");

        assert!(error.contains("timed out"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "cleanup exceeded its bounded deadline: {:?}",
            started.elapsed()
        );
    }

    /// The reported hang: the ssh client exits but a `ControlPersist` master it
    /// forked keeps the inherited stderr open, so a read-to-EOF never returns.
    #[cfg(unix)]
    #[test]
    fn cleanup_completes_when_a_helper_keeps_the_pipe_open() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 >&2 & exit 0"]);
        let started = std::time::Instant::now();
        run_remote_cleanup(command, Duration::from_secs(20))
            .expect("the leader exited successfully");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "cleanup waited on a lingering pipe holder: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn provision_script_is_idempotent_and_quotes() {
        // Guard first (re-open / post-sync no-op), then clone into the cwd `.`.
        let s = provision_repo_script("https://github.com/o/r.git", Some("feat/x"));
        assert!(
            s.starts_with("if git rev-parse --git-dir"),
            "guard first: {s}"
        );
        // sh_quote passes safe URLs/branch names through unquoted.
        assert!(
            s.contains("git clone --filter=blob:none https://github.com/o/r.git ."),
            "clone into cwd: {s}"
        );
        // Branch checkout falls back to creating it when absent on the remote.
        assert!(s.contains("git checkout feat/x 2>/dev/null || git checkout -b feat/x"));
        // A branch with a space gets single-quoted.
        assert!(provision_repo_script("u", Some("a b")).contains("git checkout 'a b'"));
        // No branch → no checkout clause.
        let s2 = provision_repo_script("git@h:o/r", None);
        assert!(!s2.contains("checkout"), "no branch ⇒ no checkout: {s2}");
        // Blank branch is treated as no branch.
        assert!(!provision_repo_script("x", Some("  ")).contains("checkout"));
    }

    #[test]
    fn provision_script_initializes_only_direct_submodules() {
        let s = provision_repo_script_with_submodules("https://x/r.git", Some("main"), true);
        assert!(s.contains("submodule update --init"));
        assert!(!s.contains("--recursive"));
        let off = provision_repo_script_with_submodules("https://x/r.git", Some("main"), false);
        assert!(!off.contains("submodule update"));
    }

    #[test]
    fn provision_script_runs_in_env_via_sh_command() {
        // A provider loc wraps the script in its control prefix + the workdir cd,
        // so the clone runs inside the env at the worktree dir.
        let loc = GitLoc::provider(
            vec!["sprite".into(), "exec".into(), "--".into()],
            "/workspace",
        );
        let script = provision_repo_script("https://x/r.git", Some("main"));
        let cmd = loc.sh_command(&script);
        let argv: Vec<String> = std::iter::once(cmd.get_program().to_string_lossy().into_owned())
            .chain(cmd.get_args().map(|a| a.to_string_lossy().into_owned()))
            .collect();
        assert_eq!(argv[0], "sprite");
        let joined = argv.join(" ");
        assert!(
            joined.contains("cd /workspace &&"),
            "cd into workdir: {joined}"
        );
        assert!(joined.contains("git clone"), "carries the clone: {joined}");
    }

    #[test]
    fn remote_roundtrip_and_argv() {
        let s = GitLoc::remote_db_string("user@box", 2222, true, "/remote/wt");
        let loc = GitLoc::from_db("/ignored", Some(&s));
        assert!(loc.is_remote());
        assert_eq!(loc.path(), "/remote/wt");
        // git_command builds an ssh invocation carrying the remote git command.
        let cmd = loc.git_command(&["status", "--short"]);
        let argv: Vec<String> = std::iter::once(cmd.get_program().to_string_lossy().into_owned())
            .chain(cmd.get_args().map(|a| a.to_string_lossy().into_owned()))
            .collect();
        assert_eq!(argv[0], "ssh");
        assert!(argv.iter().any(|a| a == "-p"));
        assert!(argv.iter().any(|a| a == "user@box"));
        assert_eq!(
            argv.last().unwrap(),
            &ssh_remote_command("git -C /remote/wt status --short")
        );
    }

    #[test]
    fn base64_encoding_is_padded_and_ascii_only() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert!(
            ssh_remote_command("\\';touch /tmp/pwn;#")
                .bytes()
                .all(|byte| byte.is_ascii())
        );
    }

    #[cfg(unix)]
    #[test]
    fn ssh_remote_command_keeps_hostile_values_data_under_fish() {
        let Some(fish) = util::which_path("fish") else {
            return;
        };
        let value = "\\';touch /tmp/pwn;#";
        let script = format!("printf '%s' {}", util::sh_quote(value));
        let output = Command::new(&fish)
            .arg("-c")
            .arg(ssh_remote_command(&script))
            .output()
            .expect("run wrapper through fish");
        assert!(output.status.success());
        assert_eq!(output.stdout.as_slice(), value.as_bytes());

        use std::io::Write as _;
        use std::process::Stdio;
        let mut child = Command::new(&fish)
            .arg("-c")
            .arg(ssh_remote_command("cat"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn wrapper that reads stdin");
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(b"stdin remains available")
            .expect("write wrapper stdin");
        let output = child.wait_with_output().expect("wait for fish wrapper");
        assert!(output.status.success());
        assert_eq!(output.stdout.as_slice(), b"stdin remains available");

        let output = Command::new(&fish)
            .arg("-c")
            .arg(ssh_remote_command("exit 23"))
            .output()
            .expect("run wrapper that returns a nonzero status");
        assert_eq!(output.status.code(), Some(23));
    }

    #[cfg(unix)]
    #[test]
    fn ssh_remote_command_rejects_partial_output_from_failed_decoders() {
        use std::os::unix::fs::PermissionsExt;

        let Some(shell) = util::which_path("sh") else {
            return;
        };
        let temp = tempfile::tempdir().expect("create decoder fixture");
        let sentinel = temp.path().join("must-not-exist");
        let fake_decoder = temp.path().join("base64");
        let partial = format!(":; touch {}", sentinel.display());
        std::fs::write(
            &fake_decoder,
            format!(
                "#!/bin/sh\nprintf '%s' {}\nexit 1\n",
                util::sh_quote(&partial)
            ),
        )
        .expect("write failing decoder");
        let mut permissions = std::fs::metadata(&fake_decoder)
            .expect("read decoder metadata")
            .permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&fake_decoder, permissions).expect("make decoder executable");

        let script = format!("printf 'decoded script ran'; touch {}", sentinel.display());
        let output = Command::new(shell)
            .arg("-c")
            .arg(ssh_remote_command(&script))
            .env("PATH", temp.path())
            .output()
            .expect("run wrapper with failing decoder");
        assert!(!output.status.success());
        assert!(
            !sentinel.exists(),
            "partial decoder output must not be evaluated"
        );
        assert!(output.stdout.is_empty());
    }

    #[test]
    fn ssh_knobs_survive_the_db_roundtrip_and_reach_the_argv() {
        // A local VM is reachable only via its generated config and key, so the
        // knobs must persist into `worktrees.location` and come back out. Losing
        // them on the round-trip is silent: the location still deserializes, the
        // worktree still looks remote, and every git read simply fails to auth.
        let mut t = SshTarget::plain("core@localhost".into(), 51234, false);
        t.identity = Some("/home/me/.ssh/podman-machine-default".into());
        t.ssh_config = Some("/home/me/.config/thegn/ssh/pm.conf".into());
        t.extra_args = vec!["-o".into(), "StrictHostKeyChecking=no".into()];

        let loc = GitLoc::from_db(
            "/ignored",
            Some(&GitLoc::remote_db_string_for(&t, "/home/core/wt")),
        );
        assert_eq!(loc.ssh(), Some(&t), "every knob round-trips");

        let cmd = loc.git_command(&["status"]);
        let argv: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        for pair in [
            ["-i", "/home/me/.ssh/podman-machine-default"],
            ["-F", "/home/me/.config/thegn/ssh/pm.conf"],
            ["-o", "StrictHostKeyChecking=no"],
        ] {
            assert!(argv.windows(2).any(|w| w == pair), "{pair:?} in {argv:?}");
        }
    }

    #[test]
    fn a_knobless_target_serializes_to_the_pre_existing_shape() {
        // The location string is compared before it is rewritten, so emitting new
        // keys for a target that uses none of them would rewrite every remote
        // worktree's row on the next hydrate for no change in meaning.
        let s = GitLoc::remote_db_string("box", 22, false, "/r/wt");
        for key in ["ssh_config", "jump_host", "identity", "extra_args"] {
            assert!(!s.contains(key), "{key} must not appear in {s}");
        }
        // And a row written before the fields existed still loads.
        let old = r#"{"host":"box","port":22,"forward_agent":false,"path":"/r/wt"}"#;
        assert_eq!(GitLoc::from_db("/ignored", Some(old)).path(), "/r/wt");
    }

    #[test]
    fn provider_roundtrip_and_argv() {
        // A managed-provider worktree: git runs *inside* the env via the control
        // prefix (e.g. `sprite exec -s <name> --`), worktree dir = the in-env path.
        let prefix = vec![
            "sprite".to_string(),
            "exec".into(),
            "-s".into(),
            "tgt".into(),
            "--".into(),
        ];
        let s = GitLoc::provider_db_string(&prefix, "/workspace");
        let loc = GitLoc::from_db("/ignored-host-path", Some(&s));
        assert!(loc.is_remote()); // not local → gix delegates to the CLI fallback
        assert!(loc.ssh().is_none());
        assert_eq!(loc.path(), "/workspace");

        let cmd = loc.git_command(&["status", "--porcelain"]);
        let argv: Vec<String> = std::iter::once(cmd.get_program().to_string_lossy().into_owned())
            .chain(cmd.get_args().map(|a| a.to_string_lossy().into_owned()))
            .collect();
        // sprite exec -s tgt -- /bin/sh -lc "git -C /workspace status --porcelain"
        assert_eq!(
            &argv[..6],
            &["sprite", "exec", "-s", "tgt", "--", "/bin/sh"]
        );
        assert_eq!(argv[6], "-lc");
        assert!(
            argv[7].contains("git -C /workspace status --porcelain"),
            "script: {}",
            argv[7]
        );
        // gh/cli/sh commands cd into the worktree first.
        let gh = loc.gh_command(&["pr", "list"]);
        let gh_argv: Vec<String> = gh
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            gh_argv
                .last()
                .unwrap()
                .contains("cd /workspace && gh pr list")
        );
    }

    #[test]
    fn env_command_prefixes_env_remotely_and_sets_it_locally() {
        let s = GitLoc::remote_db_string("box", 22, false, "/r/wt");
        let remote = GitLoc::from_db("/r/wt", Some(&s));
        let cmd = remote.git_command_env(&[("GIT_EDITOR", ":"), ("X", "a b")], &["rebase", "-i"]);
        let last = cmd
            .get_args()
            .last()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let decoded = decode_ssh_wrapper(&last);
        assert!(
            decoded.starts_with("env GIT_EDITOR=: X='a b' git -C /r/wt rebase -i"),
            "{decoded}"
        );

        let local = GitLoc::from_db("/wt/x", None);
        let cmd = local.git_command_env(&[("GIT_EDITOR", ":")], &["rebase", "-i"]);
        assert_eq!(
            std::path::Path::new(cmd.get_program()).file_name(),
            Some(std::ffi::OsStr::new("git"))
        );
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k.to_string_lossy() == "GIT_EDITOR"
                    && v.is_some_and(|v| v.to_string_lossy() == ":"))
        );
    }

    #[test]
    fn local_git_commands_scrub_repo_targeting_env() {
        // The local svc git layer must strip inherited GIT_DIR/GIT_WORK_TREE/…
        // so a poisoned ambient env can't make a `-C <worktree>` op write a
        // stray core.worktree into the shared `.git/config` (the pollution bug).
        let loc = GitLoc::from_db("/wt/x", None);
        for builder in [
            loc.git_command(&["status"]),
            loc.git_command_env(&[("GIT_EDITOR", ":")], &["rebase", "-i"]),
        ] {
            let removed: Vec<String> = builder
                .get_envs()
                .filter(|(_, v)| v.is_none())
                .map(|(k, _)| k.to_string_lossy().into_owned())
                .collect();
            for var in crate::util::GIT_ENV_VARS {
                assert!(removed.contains(&var.to_string()), "{var} not scrubbed");
            }
        }
    }

    #[test]
    fn gh_command_cds_remote() {
        let s = GitLoc::remote_db_string("box", 22, false, "/r/wt");
        let loc = GitLoc::from_db("/r/wt", Some(&s));
        let cmd = loc.gh_command(&["pr", "view"]);
        let last = cmd
            .get_args()
            .last()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(last, ssh_remote_command("cd /r/wt && gh pr view"));
    }

    #[test]
    fn worktree_locations_match_gitloc_from_db_for_persisted_rows_and_misses() {
        fn row(path: &str, location: &str, position: i64) -> crate::models::WorktreeRow {
            crate::models::WorktreeRow {
                worktree: path.into(),
                branch: String::new(),
                agent: String::new(),
                created_at: 0,
                repo_root: String::new(),
                tab_name: String::new(),
                session_name: String::new(),
                location: location.into(),
                position,
                sandbox_backend: None,
                observed_backend: None,
                folder_id: None,
                env_name: None,
                sandbox_profile: None,
            }
        }

        let ssh = GitLoc::remote_db_string("box", 22, false, "/r/wt");
        let provider =
            GitLoc::provider_db_string(&["sprite".into(), "exec".into()], "/provider/wt");
        let rows = [
            row("/r/wt", &ssh, 0),
            row("/provider/wt", &provider, 1),
            row("/blank", "", 2),
            row("/local", "local", 3),
            row("", &ssh, 4),
        ];
        let locations = WorktreeLocations::from_rows(&rows);

        let ssh_loc = locations.loc(Path::new("/r/wt"));
        assert!(ssh_loc.is_remote());
        assert_eq!(ssh_loc.path(), GitLoc::from_db("/r/wt", Some(&ssh)).path());
        let provider_loc = locations.loc(Path::new("/provider/wt"));
        assert!(provider_loc.is_remote());
        assert_eq!(
            provider_loc.path(),
            GitLoc::from_db("/provider/wt", Some(&provider)).path()
        );
        for path in ["/blank", "/local", "/unknown"] {
            assert!(matches!(locations.loc(Path::new(path)), GitLoc::Local(_)));
            assert!(matches!(
                GitLoc::from_db(
                    path,
                    match path {
                        "/blank" => Some(""),
                        "/local" => Some("local"),
                        _ => None,
                    }
                ),
                GitLoc::Local(_)
            ));
        }
        assert!(!locations.by_path.contains_key(""));
    }

    #[test]
    fn git_run_tells_empty_success_from_exit_and_unreachable_transport() {
        let dir = tempfile::tempdir().unwrap();
        let mut init = crate::util::git_cmd(dir.path());
        init.args(["init", "-q"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        assert!(matches!(
            crate::git_run::run_command(
                &mut init,
                &crate::git_run::GitPolicy::read(Duration::from_secs(10)),
                &std::sync::atomic::AtomicBool::new(false),
            ),
            crate::git_run::GitOutcome::EmptyOk
        ));
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let envs = [
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ];
        let policy = crate::git_run::GitPolicy::read(Duration::from_secs(10));
        let cancel = std::sync::atomic::AtomicBool::new(false);

        assert!(matches!(
            loc.git_run_env(&envs, &["for-each-ref"], &policy, &cancel),
            crate::git_run::GitOutcome::EmptyOk
        ));
        assert!(matches!(
            loc.git_run_env(
                &envs,
                &["config", "--get", "thegn.no-such-key"],
                &policy,
                &cancel,
            ),
            crate::git_run::GitOutcome::Exit { code: Some(1), .. }
        ));
        assert!(matches!(
            loc.git_run_env(&envs, &["rev-parse", "--git-dir"], &policy, &cancel),
            crate::git_run::GitOutcome::Ok(_)
        ));
        let provider = GitLoc::Provider {
            control_prefix: vec!["thegn-no-such-provider-368c".into()],
            path: "/workspace".into(),
        };
        assert!(matches!(
            provider.git_run(&["status"], &policy, &cancel),
            crate::git_run::GitOutcome::Spawn(error)
                if error.kind() == std::io::ErrorKind::NotFound
        ));
    }

    #[test]
    fn git_text_keeps_empty_success_and_refuses_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut init = crate::util::git_cmd(dir.path());
        init.args(["init", "-q"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        assert!(matches!(
            crate::git_run::run_command(
                &mut init,
                &crate::git_run::GitPolicy::read(Duration::from_secs(10)),
                &std::sync::atomic::AtomicBool::new(false),
            ),
            crate::git_run::GitOutcome::EmptyOk
        ));
        let loc = GitLoc::Local(dir.path().to_path_buf());
        assert_eq!(loc.git_text(&["for-each-ref"]).unwrap(), "");
        let missing = GitLoc::Local(dir.path().join("missing"));
        assert!(matches!(
            missing.git_text(&["remote"]),
            Err(crate::git_run::GitTextError::Failed(_))
        ));
    }

    #[test]
    fn git_text_staged_diff_keeps_submodule_changes_like_cached() {
        // `--staged` is git's synonym for `--cached`; both must skip the
        // `--ignore-submodules=all` guard, or a staged gitlink change vanishes.
        let dir = tempfile::tempdir().unwrap();
        init_gitloc_fixture(dir.path());
        assert!(
            util::git_cmd(dir.path())
                .args([
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    "160000,1111111111111111111111111111111111111111,sub",
                ])
                .status()
                .unwrap()
                .success()
        );
        let loc = GitLoc::Local(dir.path().to_path_buf());
        assert_eq!(
            loc.git_text(&["diff", "--cached", "--name-only"]).unwrap(),
            "sub"
        );
        assert_eq!(
            loc.git_text(&["diff", "--staged", "--name-only"]).unwrap(),
            "sub"
        );
    }

    #[test]
    fn git_out_is_bounded_and_keeps_trailing_empty_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let init = util::git_cmd(dir.path())
            .args(["-c", "commit.gpgsign=false", "init", "-q"])
            .status()
            .unwrap();
        assert!(init.success());
        std::fs::create_dir_all(dir.path().join(".git/info")).unwrap();
        let loc = GitLoc::Local(dir.path().to_path_buf());

        assert_eq!(
            loc.git_out(&["rev-parse", "--git-dir"]),
            Some(".git".into())
        );
        assert_eq!(loc.git_out(&["status", "--porcelain"]), None);

        let tiny = crate::git_run::GitPolicy {
            stdout_cap: 1,
            ..crate::git_run::GitPolicy::read(Duration::from_secs(1))
        };
        assert_eq!(
            loc.git_out_with_policy(&["rev-parse", "--git-dir"], &tiny),
            None
        );
    }

    #[test]
    fn git_out_counts_one_bounded_spawn() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            util::git_cmd(dir.path())
                .args(["-c", "commit.gpgsign=false", "init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let before = util::core_git_spawn_count();
        assert_eq!(loc.git_out(&["status", "--porcelain"]), None);
        assert!(
            util::core_git_spawn_count() > before,
            "GitLoc::git_out must count its spawn"
        );
    }

    #[test]
    fn git_path_resolution_reports_a_git_failure() {
        let dir = tempfile::tempdir().unwrap();
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let error = loc
            .resolve_git_path("rebase-merge/git-rebase-todo")
            .unwrap_err();
        assert!(error.to_string().contains("git rev-parse --git-path"));
        assert!(error.to_string().contains("Git"));
    }

    #[test]
    fn git_common_dir_resolution_reports_a_git_failure() {
        let dir = tempfile::tempdir().unwrap();
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let error = loc.resolve_git_common_dir().unwrap_err();
        assert!(error.to_string().contains("git rev-parse --git-common-dir"));
        assert!(error.to_string().contains("Git"));
    }

    fn init_gitloc_fixture(path: &std::path::Path) {
        std::fs::create_dir_all(path).unwrap();
        assert!(
            util::git_cmd(path)
                .args(["-c", "commit.gpgsign=false", "init", "-q"])
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn git_text_cancellable_observes_a_preset_cancel() {
        let dir = tempfile::tempdir().unwrap();
        init_gitloc_fixture(dir.path());
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        assert!(matches!(
            loc.git_text_cancellable(&["rev-parse", "--git-dir"], &cancelled),
            Err(crate::git_run::GitTextError::Failed(
                crate::git_run::GitOutcome::Cancelled
            ))
        ));
        let live = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(
            loc.git_text_cancellable(&["rev-parse", "--git-dir"], &live)
                .unwrap(),
            ".git"
        );
    }

    #[test]
    fn local_origin_url_is_deadline_bounded() {
        let with_origin = tempfile::tempdir().unwrap();
        init_gitloc_fixture(with_origin.path());
        assert!(
            util::git_cmd(with_origin.path())
                .args([
                    "remote",
                    "add",
                    "origin",
                    "https://example.invalid/thegn-538.git"
                ])
                .status()
                .unwrap()
                .success()
        );
        let loc = GitLoc::Local(with_origin.path().to_path_buf());
        assert_eq!(
            loc.origin_url().as_deref(),
            Some("https://example.invalid/thegn-538.git")
        );

        let without = tempfile::tempdir().unwrap();
        init_gitloc_fixture(without.path());
        assert_eq!(
            GitLoc::Local(without.path().to_path_buf()).origin_url(),
            None
        );
    }

    #[test]
    fn origin_url_outcome_memoises_answers_but_not_transient_failures() {
        use crate::git_run::GitOutcome;
        assert_eq!(
            origin_url_from_outcome(GitOutcome::Ok(b" git@h:o/r.git\n".to_vec())),
            (Some("git@h:o/r.git".to_string()), true)
        );
        assert_eq!(
            origin_url_from_outcome(GitOutcome::Ok(b" \n".to_vec())),
            (None, true)
        );
        for answer in [
            GitOutcome::EmptyOk,
            GitOutcome::EmptyRefused,
            GitOutcome::Exit {
                code: Some(2),
                stderr_tail: "error: No such remote 'origin'".into(),
            },
            GitOutcome::OutputLimit(thegn_proc::Which::Stdout),
        ] {
            assert_eq!(origin_url_from_outcome(answer), (None, true));
        }
        for transient in [
            GitOutcome::Spawn(std::io::Error::from(std::io::ErrorKind::NotFound)),
            GitOutcome::Supervise("lost".into()),
            GitOutcome::Timeout,
            GitOutcome::Cancelled,
        ] {
            assert_eq!(origin_url_from_outcome(transient), (None, false));
        }
    }

    #[test]
    fn gitloc_git_out_path_keeps_trailing_space() {
        let dir = tempfile::tempdir().unwrap();
        let spaced = dir.path().join("wt ");
        init_gitloc_fixture(&spaced);
        let loc = GitLoc::Local(spaced.clone());
        let top = loc.git_out_path(&["rev-parse", "--show-toplevel"]).unwrap();
        assert_eq!(top, std::fs::canonicalize(&spaced).unwrap());
        assert!(top.to_string_lossy().ends_with("wt "));

        // `--git-common-dir` prints a relative `.git` here; it joins onto the
        // location path and keeps the trailing space.
        let common = loc.resolve_git_common_dir().unwrap();
        assert_eq!(common, spaced.join(".git"));
        assert!(matches!(
            loc.git_out_path(&["status", "--porcelain"]),
            Err(util::GitPathError::Empty)
        ));
    }

    #[test]
    fn remote_path_rejects_non_utf8() {
        assert_eq!(
            remote_path_from_bytes(b"/srv/wt \n").unwrap(),
            PathBuf::from("/srv/wt ")
        );
        assert!(matches!(
            remote_path_from_bytes(b"/a\xff\n"),
            Err(util::GitPathError::UnsupportedRemotePath)
        ));
        assert!(matches!(
            remote_path_from_bytes(b"\n"),
            Err(util::GitPathError::Empty)
        ));
        assert!(matches!(
            remote_path_from_bytes(b"/a\nb\n"),
            Err(util::GitPathError::Malformed)
        ));
    }

    #[test]
    fn remote_git_out_path_reports_an_unreachable_transport() {
        let provider = GitLoc::Provider {
            control_prefix: vec!["thegn-no-such-provider-368c".into()],
            path: "/workspace".into(),
        };
        assert!(matches!(
            provider.git_out_path(&["rev-parse", "--show-toplevel"]),
            Err(util::GitPathError::Git(crate::git_run::GitOutcome::Spawn(
                _
            )))
        ));
        let error = provider.resolve_git_common_dir().unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("git rev-parse --git-common-dir failed: ")
        );
    }
}
