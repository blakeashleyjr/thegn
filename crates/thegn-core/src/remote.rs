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

use crate::store::WorkspaceStore;
use crate::util;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Deadline for typed GitLoc reads, matching the thegn-svc default git read timeout.
pub const GITLOC_READ_DEADLINE: Duration = Duration::from_secs(60);
/// Remote checkout cleanup is best-effort and must not hold up a local delete.
const REMOTE_CLEANUP_DEADLINE: Duration = Duration::from_secs(10);

/// Sequencer files and BISECT_LOG are tiny; cap remote/provider capture so a
/// hostile or corrupted gitdir cannot stream unbounded data into host memory.
const GIT_PATH_READ_LIMIT: usize = 8 * 1024 * 1024;
/// Bound conditional git-path rewrites to the same wait used by svc mutations.
const GIT_PATH_LOCK_WAIT: Duration = Duration::from_secs(120);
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
        let mux = control_mux_for_ssh(
            &self.host,
            self.port,
            self.ssh_config.as_deref(),
            self.jump_host.as_deref(),
            self.identity.as_deref(),
            &self.extra_args,
        );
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
}

/// Whether ssh connection sharing (ControlMaster) is used for one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMux {
    /// Share one master: `template` is the ControlPath handed to ssh and
    /// `concrete` the socket ssh binds for it (master hygiene, doctor). The
    /// template is based on the effective user, host and port from `ssh -G`,
    /// with literal `%` bytes escaped as `%%` for OpenSSH expansion.
    Auto {
        template: PathBuf,
        concrete: PathBuf,
    },
    /// No sharing: `ControlMaster=no`, `ControlPath=none`.
    Off(MuxOffReason),
}

/// Why connection sharing is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxOffReason {
    /// Win32-OpenSSH has no ControlMaster, and the template's `:` is not a
    /// valid Windows path character.
    WindowsOpenSsh,
    /// The socket path would exceed [`SUN_PATH_BUDGET`].
    PathTooLong,
    /// The caller knows no host (the bare [`ssh_base`] wrapper), or the
    /// destination cannot name a socket file (empty, or contains `/`).
    NoHost,
}

impl MuxOffReason {
    /// The reason in words, for doctor.
    pub fn as_str(self) -> &'static str {
        match self {
            MuxOffReason::WindowsOpenSsh => "Win32-OpenSSH has no ControlMaster",
            MuxOffReason::PathTooLong => "control socket path too long",
            MuxOffReason::NoHost => "no host",
        }
    }
}

/// The longest control socket path thegn hands ssh: macOS `sun_path` is 104
/// bytes including the NUL, ssh appends a 17-byte temporary suffix while
/// binding, and 2 bytes of margin. Stricter than Linux's 108.
pub const SUN_PATH_BUDGET: usize = 84;

/// The multiplexing decision for a literal identity and port on `os`, with
/// sockets under `run_dir`. Pure. Windows is always off; on Unix a concrete
/// socket path over [`SUN_PATH_BUDGET`] bytes is off (warned once per process),
/// otherwise the literal identity path is used.
pub fn control_mux_on(
    os: crate::sandbox_backend::HostOs,
    run_dir: &Path,
    destination: &str,
    port: u16,
) -> ControlMux {
    if os == crate::sandbox_backend::HostOs::Windows {
        return ControlMux::Off(MuxOffReason::WindowsOpenSsh);
    }
    if destination.is_empty() || destination.contains('/') {
        return ControlMux::Off(MuxOffReason::NoHost);
    }
    control_mux_on_identity(os, run_dir, destination, port)
}

fn control_mux_on_identity(
    os: crate::sandbox_backend::HostOs,
    run_dir: &Path,
    identity: &str,
    port: u16,
) -> ControlMux {
    if os == crate::sandbox_backend::HostOs::Windows {
        return ControlMux::Off(MuxOffReason::WindowsOpenSsh);
    }
    let name = format!("ssh-{identity}:{port}");
    let concrete = run_dir.join(&name);
    if concrete.as_os_str().len() > SUN_PATH_BUDGET {
        static LONG_PATH_WARN: std::sync::Once = std::sync::Once::new();
        LONG_PATH_WARN.call_once(|| {
            tracing::warn!(
                target: "thegn::ssh",
                host = identity,
                budget = SUN_PATH_BUDGET,
                "ssh control socket path too long; connection sharing is off"
            );
        });
        return ControlMux::Off(MuxOffReason::PathTooLong);
    }
    ControlMux::Auto {
        // ssh expands `%` tokens in ControlPath; escape the literal ones so
        // the bound socket is exactly `concrete`.
        template: PathBuf::from(run_dir.to_string_lossy().replace('%', "%%"))
            .join(name.replace('%', "%%")),
        concrete,
    }
}

/// Resolve the identity OpenSSH will use for a target before selecting its
/// multiplexing socket. `ssh -G` applies the same config and command-line
/// options without opening a connection.
pub fn control_mux_for_ssh(
    host: &str,
    port: u16,
    ssh_config: Option<&str>,
    jump_host: Option<&str>,
    identity: Option<&str>,
    extra_args: &[String],
) -> ControlMux {
    if checked_ssh_destination(host).is_err() {
        return ControlMux::Off(MuxOffReason::NoHost);
    }
    let mut argv = vec!["-G".to_string()];
    if port != 22 {
        argv.extend(["-p".into(), port.to_string()]);
    }
    if let Some(config) = ssh_config {
        argv.extend(["-F".into(), config.to_string()]);
    }
    if let Some(jump) = jump_host {
        argv.extend(["-J".into(), jump.to_string()]);
    }
    if let Some(identity) = identity {
        argv.extend(["-i".into(), identity.to_string()]);
    }
    argv.extend(extra_args.iter().cloned());
    argv.push("--".into());
    argv.push(host.to_string());
    let Ok(output) = Command::new("ssh").args(argv).output() else {
        return ControlMux::Off(MuxOffReason::NoHost);
    };
    if !output.status.success() {
        return ControlMux::Off(MuxOffReason::NoHost);
    }
    let resolved = String::from_utf8_lossy(&output.stdout);
    let mut hostname = None;
    let mut user = None;
    let mut resolved_port = None;
    for line in resolved.lines() {
        if let Some(value) = line.strip_prefix("hostname ") {
            hostname = Some(value.trim());
        } else if let Some(value) = line.strip_prefix("user ") {
            user = Some(value.trim());
        } else if let Some(value) = line.strip_prefix("port ") {
            resolved_port = value.trim().parse::<u16>().ok();
        }
    }
    let (Some(hostname), Some(user), Some(resolved_port)) = (hostname, user, resolved_port) else {
        return ControlMux::Off(MuxOffReason::NoHost);
    };
    control_mux_on_identity(
        crate::sandbox_backend::host_os(),
        &util::thegn_dir().join("run"),
        &format!("{user}@{hostname}"),
        resolved_port,
    )
}

/// [`control_mux_on`] for this host: `destination` is the `user@host` or bare
/// host string handed to ssh, sockets under `<thegn_dir>/run`.
pub fn control_mux(destination: &str, port: u16) -> ControlMux {
    control_mux_on(
        crate::sandbox_backend::host_os(),
        &util::thegn_dir().join("run"),
        destination,
        port,
    )
}

/// The ssh options for a multiplexing decision.
pub fn mux_args(mux: &ControlMux, persist_secs: u64) -> Vec<String> {
    match mux {
        ControlMux::Auto { template, .. } => vec![
            "-o".into(),
            "ControlMaster=auto".into(),
            "-o".into(),
            format!("ControlPath={}", template.display()),
            "-o".into(),
            format!("ControlPersist={persist_secs}"),
        ],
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
    if let ControlMux::Auto { template, .. } = mux {
        static RUN_DIR_ONCE: std::sync::Once = std::sync::Once::new();
        let rd = template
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

/// The concrete ControlMaster socket path for a destination + port pair —
/// the socket ssh binds for [`control_mux`]'s ControlPath. Used by master
/// hygiene (`ssh -O check` / stale-socket unlink); callers pass the same
/// `user@host` or bare-host string they hand to ssh.
///
/// `None` when connection sharing is off for this host ([`control_mux`]):
/// there is no socket to check or clear.
pub fn control_path(host: &str, port: u16) -> Option<PathBuf> {
    match control_mux(host, port) {
        ControlMux::Auto { concrete, .. } => Some(concrete),
        ControlMux::Off(_) => None,
    }
}

/// Concrete socket path for an SSH target with per-placement options.
pub fn control_path_for_ssh(
    host: &str,
    port: u16,
    ssh_config: Option<&str>,
    jump_host: Option<&str>,
    identity: Option<&str>,
    extra_args: &[String],
) -> Option<PathBuf> {
    match control_mux_for_ssh(host, port, ssh_config, jump_host, identity, extra_args) {
        ControlMux::Auto { concrete, .. } => Some(concrete),
        ControlMux::Off(_) => None,
    }
}

/// Resolve the remote `$HOME` over ssh, so we can store absolute remote paths
/// (a `~` would not survive the shell-quoting in the git shim).
pub fn remote_home(ssh: &SshTarget) -> Option<String> {
    let host = match checked_ssh_destination(&ssh.host) {
        Ok(host) => host,
        Err(error) => {
            tracing::warn!(target: "thegn::ssh", %error, "refusing remote home lookup");
            return None;
        }
    };
    let mut argv = ssh.ssh_base(true);
    argv.push("--".into());
    argv.push(host.to_string());
    argv.push("printf %s \"$HOME\"".into());
    let out = Command::new(&argv[0]).args(&argv[1..]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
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
                if let Ok(remote) = serde_json::from_str::<RemoteLoc>(&location)
                    && checked_ssh_destination(&remote.host).is_err()
                {
                    return Err("worktree location has an unsafe ssh destination".into());
                }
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
    ///
    /// An ssh blob whose host is not a safe ssh destination (empty, starts
    /// with `-`, or holds whitespace/control bytes) remains a remote location
    /// for callers that classify rows, such as prune. Checked resolvers refuse
    /// it, and SSH argv ends options before the destination.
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
            Ok(r) if checked_ssh_destination(&r.host).is_err() => {
                tracing::warn!(
                    target: "thegn::ssh",
                    path,
                    "worktree location has an unsafe ssh destination; preserving remote classification"
                );
                GitLoc::Remote {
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
                }
            }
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
    /// Remote commands use ssh's interactive authentication mode and a single
    /// quoted remote shell command. Providers have no interactive prefix in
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
                argv.push(util::sh_join(&["/bin/sh".into(), "-lc".into(), remote]));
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

    /// Best-effort `rm -rf` of THIS worktree's own directory on the box it lives
    /// on (ssh remote or provider env) — the local delete path can't reach a
    /// remote checkout, so it would otherwise leak. ONLY the worktree dir is
    /// removed; the shared base image + warm volumes (labelled
    /// `thegn.managed`) are untouched. No-op for a local loc (the caller
    /// removes that itself) or an empty/`~`/`/` path (never `rm -rf /`).
    ///
    /// THE-2731: bounded by a 10 s deadline, and complete when the ssh client
    /// exits even if a `ControlPersist` mux master it spawned keeps the
    /// inherited stdio pipes open. `Err` is for the caller to warn about; a
    /// lingering remote dir is reclaimable via `host rm-cache`.
    pub fn remove_remote_dir(&self) -> Result<(), String> {
        let path = self.path();
        let p = path.trim();
        if p.is_empty() || p == "/" || p == "~" {
            return Ok(());
        }
        let script = format!("rm -rf {}", util::sh_quote(p));
        let command = match self {
            GitLoc::Local(_) => return Ok(()),
            GitLoc::Remote { ssh, .. } => self.ssh_command(ssh, script),
            GitLoc::Provider { control_prefix, .. } => {
                self.provider_command(control_prefix, script)
            }
        };
        run_remote_cleanup(command, REMOTE_CLEANUP_DEADLINE)
    }

    /// A `Command` running `git -C <path> <args>` — locally, or over ssh.
    pub fn git_command(&self, args: &[&str]) -> Command {
        match self {
            GitLoc::Local(p) => {
                // Via `util::git_cmd` so the parent's repo-targeting env
                // (GIT_DIR/GIT_WORK_TREE/…) is scrubbed: this is the production
                // write layer (commits, worktree-adds, rebases), and a leaked
                // GIT_DIR pointing at the shared `.git` would make a `-C
                // <worktree>` reinit/config op write a stray `core.worktree`
                // into the shared config. See [`util::GIT_ENV_VARS`].
                let mut c = util::git_cmd(p);
                c.args(args);
                c
            }
            GitLoc::Remote { ssh, path } => self.ssh_command(ssh, {
                let mut git = vec!["git".to_string(), "-C".into(), path.clone()];
                git.extend(args.iter().map(|s| s.to_string()));
                util::sh_join(&git)
            }),
            GitLoc::Provider {
                control_prefix,
                path,
            } => self.provider_command(control_prefix, {
                let mut git = vec!["git".to_string(), "-C".into(), path.clone()];
                git.extend(args.iter().map(|s| s.to_string()));
                util::sh_join(&git)
            }),
        }
    }

    /// A `Command` running `gh <args>` with cwd = the worktree — locally, or over
    /// ssh (so `gh` auto-detects the repo from its remote on the remote host).
    pub fn gh_command(&self, args: &[&str]) -> Command {
        match self {
            GitLoc::Local(p) => {
                let mut c = Command::new("gh");
                c.current_dir(p).args(args);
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
    pub fn cli_command(&self, bin: &str, args: &[&str]) -> Command {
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

    /// The control-plane ssh invocation. `--` ends ssh's options before the
    /// destination, so a host that slipped past [`GitLoc::from_db`]'s check
    /// (a directly built `GitLoc::Remote`) is never parsed as an option.
    fn ssh_command(&self, ssh: &SshTarget, remote_cmd: String) -> Command {
        let mut argv = ssh.ssh_base(true);
        argv.push("--".into());
        argv.push(ssh.host.clone());
        argv.push(remote_cmd);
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
        c
    }

    /// Like [`git_command`](Self::git_command), with extra environment
    /// variables. Locally they go on the `Command`; remotely they become an
    /// `env K=V … git …` prefix inside the ssh shell string (values
    /// sh-quoted), since ssh does not forward arbitrary client env.
    pub fn git_command_env(&self, envs: &[(&str, &str)], args: &[&str]) -> Command {
        match self {
            GitLoc::Local(p) => {
                // Scrub the parent's repo-targeting env first (see
                // [`git_command`]); the caller's explicit `envs` are applied
                // after, so an intentional GIT_* override still takes effect.
                let mut c = util::git_cmd(p);
                c.args(args);
                for (k, v) in envs {
                    c.env(k, v);
                }
                c
            }
            GitLoc::Remote { ssh, path } => {
                self.ssh_command(ssh, Self::env_git_script(envs, path, args))
            }
            GitLoc::Provider {
                control_prefix,
                path,
            } => self.provider_command(control_prefix, Self::env_git_script(envs, path, args)),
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
    fn resolve_git_path(&self, rel: &str) -> std::io::Result<String> {
        let p = self
            .git_text(&["rev-parse", "--git-path", rel])
            .map_err(|error| {
                std::io::Error::other(format!("git rev-parse --git-path {rel:?} failed: {error}"))
            })?;
        if p.is_empty() {
            return Err(std::io::Error::other(format!(
                "git rev-parse --git-path {rel:?} returned no path"
            )));
        }
        // rev-parse may answer relative to the worktree; anchor it.
        if p.starts_with('/') {
            Ok(p)
        } else {
            Ok(format!("{}/{p}", self.path()))
        }
    }

    fn resolve_git_common_dir(&self) -> std::io::Result<PathBuf> {
        let common_dir = match self.git_out_path(&["rev-parse", "--git-common-dir"]) {
            Ok(path) => path,
            Err(util::GitPathError::Empty) => {
                return Err(std::io::Error::other(
                    "git rev-parse --git-common-dir returned no path",
                ));
            }
            Err(error) => {
                return Err(std::io::Error::other(format!(
                    "git rev-parse --git-common-dir failed: {error}"
                )));
            }
        };
        Ok(if common_dir.is_absolute() {
            common_dir
        } else {
            Path::new(&self.path()).join(common_dir)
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

    fn read_git_path_checked_limited(
        &self,
        rel: &str,
        limit: usize,
    ) -> std::io::Result<Option<Vec<u8>>> {
        self.read_git_path_checked_within(rel, limit, GITLOC_READ_DEADLINE)
    }

    fn read_git_path_checked_within(
        &self,
        rel: &str,
        limit: usize,
        deadline: Duration,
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
                let script = tagged_git_path_read_ssh_command(&p);
                read_tagged_bounded(self.ssh_command(ssh, script), rel, limit, deadline)
            }
            GitLoc::Provider { control_prefix, .. } => {
                let script = tagged_git_path_read_script(&p);
                read_tagged_bounded(
                    self.provider_command(control_prefix, script),
                    rel,
                    limit,
                    deadline,
                )
            }
        }
    }

    /// Write a file inside the gitdir (e.g. a prepared rebase todo).
    pub fn write_git_path(&self, rel: &str, bytes: &[u8]) -> std::io::Result<()> {
        let p = self.resolve_git_path(rel)?;
        if let GitLoc::Local(_) = self {
            let path = Path::new(&p);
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
            let nonce = GIT_PATH_WRITE_NONCE.fetch_add(1, Ordering::Relaxed);
            let temporary =
                PathBuf::from(format!("{}.thegn-tmp.{}.{}", p, std::process::id(), nonce));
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
        let script = atomic_git_path_write_script(&p, bytes.len());
        let cmd = match self {
            GitLoc::Remote { ssh, .. } => {
                self.ssh_command(ssh, atomic_git_path_write_ssh_command(&p, bytes.len()))
            }
            GitLoc::Provider { control_prefix, .. } => {
                self.provider_command(control_prefix, script)
            }
            GitLoc::Local(_) => unreachable!("handled above"),
        };
        let st = run_git_path_writer(cmd, bytes, rel, GITLOC_READ_DEADLINE)?;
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
            return crate::fsperm::write_owner_only_new(Path::new(&p), bytes);
        }
        let cmd = match self {
            GitLoc::Remote { ssh, .. } => {
                self.ssh_command(ssh, exclusive_git_path_write_ssh_command(&p, bytes.len()))
            }
            GitLoc::Provider { control_prefix, .. } => self.provider_command(
                control_prefix,
                exclusive_git_path_write_script(&p, bytes.len()),
            ),
            GitLoc::Local(_) => unreachable!("handled above"),
        };
        let status = run_git_path_writer(cmd, bytes, rel, GITLOC_READ_DEADLINE)?;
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
        if let GitLoc::Local(_) = self {
            let _lock = crate::util::try_lock_git_mutations_within(Path::new(&self.path()), wait)
                .map_err(|error| {
                std::io::Error::other(format!(
                    "refusing to rewrite git path {rel:?}: git-mutation lock unavailable: {error}"
                ))
            })?;
            let path = Path::new(&p);
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(std::io::Error::other(format!(
                        "refusing to write git path {rel:?} through a symlink"
                    )));
                }
                Ok(_) => {}
                Err(error) => return Err(error),
            }
            let nonce = GIT_PATH_WRITE_NONCE.fetch_add(1, Ordering::Relaxed);
            let temporary =
                PathBuf::from(format!("{}.thegn-tmp.{}.{}", p, std::process::id(), nonce));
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

        let expected_len = expected.len();
        let common_dir = self.resolve_git_common_dir()?;
        let lock_path = common_dir
            .join("thegn-git.lock")
            .to_string_lossy()
            .into_owned();
        let wait_secs = wait.as_secs().max(1);
        let script =
            cas_git_path_write_script(&p, expected_len, bytes.len(), &lock_path, wait_secs);
        let cmd = match self {
            GitLoc::Remote { ssh, .. } => self.ssh_command(
                ssh,
                cas_git_path_write_ssh_command(
                    &p,
                    expected_len,
                    bytes.len(),
                    &lock_path,
                    wait_secs,
                ),
            ),
            GitLoc::Provider { control_prefix, .. } => {
                self.provider_command(control_prefix, script)
            }
            GitLoc::Local(_) => unreachable!("handled above"),
        };
        let mut payload = Vec::with_capacity(expected.len().saturating_add(bytes.len()));
        payload.extend_from_slice(expected);
        payload.extend_from_slice(bytes);
        // The remote side may wait up to `wait` for the lock before it reads
        // the payload, so the transport deadline covers that wait too.
        let deadline = GITLOC_READ_DEADLINE.saturating_add(Duration::from_secs(wait_secs));
        let status = run_git_path_writer(cmd, &payload, rel, deadline)?;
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
        let policy = crate::git_run::GitPolicy {
            stdout_cap: 64 * 1024 * 1024,
            ..crate::git_run::GitPolicy::read(GITLOC_READ_DEADLINE)
        };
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
        crate::util::note_core_git_spawn();
        crate::git_spawn_stats::record_at(args, std::panic::Location::caller());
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
        crate::util::note_core_git_spawn();
        crate::git_spawn_stats::record_at(args, std::panic::Location::caller());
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
        crate::util::note_core_git_spawn();
        crate::git_spawn_stats::record_at(args, std::panic::Location::caller());
        crate::git_run::run_command(&mut self.git_command(args), policy, cancel)
    }

    /// Read trimmed UTF-8 output with the named 60-second read deadline; empty
    /// success is `Ok("")`, while command and decoding failures remain typed.
    pub fn git_text(&self, args: &[&str]) -> Result<String, crate::git_run::GitTextError> {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        self.git_text_cancellable(args, &cancel)
    }

    /// [`Self::git_text`] that also observes `cancel`: a set flag stops the
    /// command and reports [`crate::git_run::GitOutcome::Cancelled`].
    pub fn git_text_cancellable(
        &self,
        args: &[&str],
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<String, crate::git_run::GitTextError> {
        self.git_run(
            args,
            &crate::git_run::GitPolicy::read(GITLOC_READ_DEADLINE),
            cancel,
        )
        .into_text()
        .map(|text| text.trim().to_string())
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

fn checked_ssh_destination(host: &str) -> Result<&str, String> {
    if host.is_empty() {
        return Err("SSH destination is empty; refusing to run ssh".into());
    }
    if host.starts_with('-') {
        return Err("SSH destination may not start with '-'; refusing to run ssh".into());
    }
    if host
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(
            "SSH destination contains whitespace or control bytes; refusing to run ssh".into(),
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

fn atomic_git_path_write_script(path: &str, len: usize) -> String {
    let quoted = util::sh_quote(path);
    format!(
        "set -C; umask 077; p={quoted}; t=\"$p.thegn-tmp.$$\"; \
         [ ! -L \"$p\" ] && [ ! -d \"$p\" ] || exit 1; \
         created=0; trap 'if [ \"$created\" = 1 ]; then rm -f -- \"$t\"; fi' 0; \
         trap 'exit 1' HUP INT TERM; : > \"$t\" || exit 1; created=1; \
         set +C; cat > \"$t\" && [ \"$(wc -c < \"$t\")\" -eq {len} ] && mv -f -- \"$t\" \"$p\""
    )
}

fn atomic_git_path_write_ssh_command(path: &str, len: usize) -> String {
    let script = atomic_git_path_write_script(path, len);
    format!("sh -c {}", util::sh_quote(&script))
}

/// Create `path` with exactly `len` bytes from stdin, only if nothing is
/// there. The payload goes to a noclobber temporary first and is published
/// with `ln` (a hard link fails when the name exists), so a transport that
/// drops mid-stream leaves no truncated file under the final name: the
/// length check fails and the exit trap removes the temporary. Exit 73 means
/// the name already exists.
fn exclusive_git_path_write_script(path: &str, len: usize) -> String {
    let quoted = util::sh_quote(path);
    format!(
        "set -C; umask 077; p={quoted}; t=\"$p.thegn-tmp.$$\"; \
         [ ! -e \"$p\" ] && [ ! -L \"$p\" ] || exit 73; \
         created=0; trap 'if [ \"$created\" = 1 ]; then rm -f -- \"$t\"; fi' 0; \
         trap 'exit 1' HUP INT TERM; : > \"$t\" || exit 1; created=1; \
         set +C; cat > \"$t\" || exit 1; [ \"$(wc -c < \"$t\")\" -eq {len} ] || exit 1; \
         if link \"$t\" \"$p\"; then exit 0; fi; \
         if [ -e \"$p\" ] || [ -L \"$p\" ]; then exit 73; fi; exit 1"
    )
}

fn exclusive_git_path_write_ssh_command(path: &str, len: usize) -> String {
    let script = exclusive_git_path_write_script(path, len);
    format!("sh -c {}", util::sh_quote(&script))
}

fn cas_git_path_write_script(
    path: &str,
    expected_len: usize,
    replacement_len: usize,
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
         [ \"$(wc -c < \"$t\")\" -eq {replacement_len} ] || exit 1; \\
         cmp -s -- \"$e\" \"$p\"; cmp_status=$?; \
         if [ \"$cmp_status\" -eq 1 ]; then exit 42; fi; \
         [ \"$cmp_status\" -eq 0 ] || exit 1; mv -f -- \"$t\" \"$p\""
    )
}

fn cas_git_path_write_ssh_command(
    path: &str,
    expected_len: usize,
    replacement_len: usize,
    lock_path: &str,
    wait_secs: u64,
) -> String {
    let script =
        cas_git_path_write_script(path, expected_len, replacement_len, lock_path, wait_secs);
    format!("sh -c {}", util::sh_quote(&script))
}

/// Capture a tagged remote git-path read with a strict payload limit and a
/// wall-clock `deadline`. The read runs under `thegn_proc` supervision: an
/// over-limit payload, a hung transport or provider exec, or a remote `cat`
/// blocked on a FIFO ends the run, and the process group is killed and reaped
/// before the error is returned, so the calling worker thread never waits
/// unbounded.
fn read_tagged_bounded(
    mut command: Command,
    rel: &str,
    limit: usize,
    deadline: Duration,
) -> std::io::Result<Option<Vec<u8>>> {
    use crate::git_run::GitOutcome;

    let capture_limit = limit
        .checked_add(1)
        .ok_or_else(|| std::io::Error::other("git path read limit is too large"))?;
    let policy = crate::git_run::GitPolicy {
        deadline,
        stdout_cap: capture_limit,
        stderr_tail: 1024,
        empty_ok: true,
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    match crate::git_run::run_command(&mut command, &policy, &cancel) {
        GitOutcome::Ok(bytes) => tagged_git_path_read_result(rel, &bytes),
        GitOutcome::EmptyOk | GitOutcome::EmptyRefused => tagged_git_path_read_result(rel, &[]),
        GitOutcome::OutputLimit(thegn_proc::Which::Stdout) => Err(std::io::Error::other(format!(
            "git path {rel:?} exceeds {limit} bytes"
        ))),
        GitOutcome::Timeout => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "read of git path {rel:?} timed out after {}s",
                deadline.as_secs_f32()
            ),
        )),
        GitOutcome::Spawn(error) => Err(error),
        GitOutcome::Exit { code, .. } => Err(std::io::Error::other(format!(
            "read git path {rel:?} failed with exit status {code:?}"
        ))),
        other => Err(std::io::Error::other(format!(
            "read git path {rel:?} failed: {other}"
        ))),
    }
}

/// Feed `input` to a remote/provider git-path writer and wait for its exit
/// status, bounded by `deadline`. On expiry (a hung transport, a provider
/// prefix that never returns, a remote that never drains stdin) the process
/// group is killed and reaped and a `TimedOut` error is returned. A writer
/// that exits successfully without consuming its whole payload is an error:
/// the far side cannot have written what was sent.
fn run_git_path_writer(
    mut command: Command,
    input: &[u8],
    rel: &str,
    deadline: Duration,
) -> std::io::Result<std::process::ExitStatus> {
    let limits = thegn_proc::Limits {
        quiesce_after_leader: Some(Duration::ZERO),
        term_grace: Duration::from_millis(200),
        ..thegn_proc::Limits::silent(deadline)
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let (run, feed) = thegn_proc::run_with_input(&mut command, &limits, input, &cancel);
    match (run.end, run.leader) {
        (thegn_proc::End::LeaderExited, thegn_proc::Leader::Reaped(status)) => {
            if status.success() && !feed.complete {
                return Err(std::io::Error::other(format!(
                    "write of git path {rel:?} exited before reading its payload"
                )));
            }
            Ok(status)
        }
        (thegn_proc::End::TimedOut, _) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "write of git path {rel:?} timed out after {}s",
                deadline.as_secs_f32()
            ),
        )),
        (thegn_proc::End::Spawn(error), _) => Err(error),
        (end, leader) => Err(std::io::Error::other(format!(
            "write of git path {rel:?} was not supervised to completion ({end:?}, {leader:?})"
        ))),
    }
}

fn tagged_git_path_read_result(rel: &str, stdout: &[u8]) -> std::io::Result<Option<Vec<u8>>> {
    match stdout.split_first() {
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

    use crate::sandbox_backend::HostOs;

    fn short_run() -> PathBuf {
        PathBuf::from("/r")
    }

    #[test]
    fn ssh_base_has_keepalives_and_multiplexing() {
        // A real (short) run dir: the Auto arm creates it once.
        let dir = tempfile::tempdir().unwrap();
        let mux = control_mux_on(HostOs::Linux, dir.path(), "u@h", 22);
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
        assert!(joined.contains("ssh-u@h:22"), "{joined}");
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
        let mux = control_mux_on(HostOs::Windows, &short_run(), "u@h", 22);
        assert_eq!(mux, ControlMux::Off(MuxOffReason::WindowsOpenSsh));
        let joined = ssh_base_with(22, false, true, &mux).join(" ");
        assert!(joined.contains("-o ControlMaster=no"), "{joined}");
        assert!(joined.contains("-o ControlPath=none"), "{joined}");
        assert!(!joined.contains("ssh-u@h"), "{joined}");
    }

    #[test]
    fn long_run_dir_disables_mux() {
        // A 90-byte socket path: over the 84-byte budget.
        let run = PathBuf::from(format!("/{}", "d".repeat(72)));
        let mux = control_mux_on(HostOs::Linux, &run, "user@host", 22);
        assert_eq!(mux, ControlMux::Off(MuxOffReason::PathTooLong));
        let joined = mux_args(&mux, 300).join(" ");
        assert!(joined.contains("ControlMaster=no"), "{joined}");
        // A path of exactly the budget still multiplexes.
        let exact = PathBuf::from(format!("/{}", "d".repeat(SUN_PATH_BUDGET - 1 - 17)));
        let concrete = exact.join("ssh-user@host:22");
        assert_eq!(concrete.as_os_str().len(), SUN_PATH_BUDGET);
        assert!(matches!(
            control_mux_on(HostOs::MacOs, &exact, "user@host", 22),
            ControlMux::Auto { .. }
        ));
    }

    #[test]
    fn short_path_keeps_readable_template() {
        let mux = control_mux_on(HostOs::Linux, &short_run(), "u@h", 2222);
        assert_eq!(
            mux,
            ControlMux::Auto {
                template: PathBuf::from("/r/ssh-u@h:2222"),
                concrete: PathBuf::from("/r/ssh-u@h:2222"),
            }
        );
        let joined = mux_args(&mux, 300).join(" ");
        assert!(joined.contains("ControlPath=/r/ssh-u@h:2222"), "{joined}");
        assert!(joined.contains("ControlPersist=300"), "{joined}");
    }

    #[test]
    fn control_path_none_when_off() {
        // Mirrors `control_path`: Some iff the decision is Auto.
        let auto = control_mux_on(HostOs::Linux, &short_run(), "u@h", 22);
        let off = control_mux_on(HostOs::Windows, &short_run(), "u@h", 22);
        let path_of = |mux: &ControlMux| match mux {
            ControlMux::Auto { concrete, .. } => Some(concrete.clone()),
            ControlMux::Off(_) => None,
        };
        assert_eq!(path_of(&auto), Some(PathBuf::from("/r/ssh-u@h:22")));
        assert_eq!(path_of(&off), None);
        assert_eq!(
            MuxOffReason::WindowsOpenSsh.as_str(),
            "Win32-OpenSSH has no ControlMaster"
        );
    }

    /// THE-3530 regression: ssh expands `%r@%h` to the ssh_config `User` and
    /// resolved `HostName`, so for `Host box` / `HostName 10.0.0.5` /
    /// `User dev` the master bound `ssh-dev@10.0.0.5:22` while doctor and
    /// hygiene looked for `ssh-$USER@box:22`. The ControlPath handed to ssh
    /// must name the very socket thegn checks: no ssh-side tokens at all.
    #[test]
    fn control_path_template_is_the_concrete_socket_for_an_aliased_host() {
        for destination in ["box", "dev@box", "u@h"] {
            let ControlMux::Auto { template, concrete } =
                control_mux_on(HostOs::Linux, &short_run(), destination, 22)
            else {
                panic!("short run dir multiplexes");
            };
            assert_eq!(template, concrete, "{destination}");
            assert_eq!(concrete, short_run().join(format!("ssh-{destination}:22")));
            let template = template.to_string_lossy();
            assert!(!template.contains("%r"), "{template}");
            assert!(!template.contains("%h"), "{template}");
            assert!(!template.contains("%p"), "{template}");
        }
        // A literal `%` (an IPv6 zone id) is escaped for ssh's expansion and
        // left as-is in the socket path ssh binds.
        let ControlMux::Auto { template, concrete } =
            control_mux_on(HostOs::Linux, &short_run(), "fe80::1%en0", 22)
        else {
            panic!("short run dir multiplexes");
        };
        assert_eq!(template, short_run().join("ssh-fe80::1%%en0:22"));
        assert_eq!(concrete, short_run().join("ssh-fe80::1%en0:22"));
        let ControlMux::Auto { template, concrete } =
            control_mux_on(HostOs::Linux, Path::new("/r%cache"), "box", 22)
        else {
            panic!("short run dir multiplexes");
        };
        assert_eq!(template, PathBuf::from("/r%%cache/ssh-box:22"));
        assert_eq!(concrete, PathBuf::from("/r%cache/ssh-box:22"));
        // A destination that cannot name a socket file does not multiplex.
        for bad in ["", "a/b"] {
            assert_eq!(
                control_mux_on(HostOs::Linux, &short_run(), bad, 22),
                ControlMux::Off(MuxOffReason::NoHost)
            );
        }
    }

    #[test]
    fn ssh_config_resolution_is_part_of_the_mux_identity() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.conf");
        let second = dir.path().join("second.conf");
        std::fs::write(&first, "Host box\n  HostName 192.0.2.10\n  User alice\n").unwrap();
        std::fs::write(&second, "Host box\n  HostName 192.0.2.11\n  User bob\n").unwrap();
        let first = control_mux_for_ssh("box", 22, Some(first.to_str().unwrap()), None, None, &[]);
        let second =
            control_mux_for_ssh("box", 22, Some(second.to_str().unwrap()), None, None, &[]);
        let concrete = |mux: ControlMux| match mux {
            ControlMux::Auto { concrete, .. } => concrete,
            ControlMux::Off(reason) => panic!("expected SSH config to resolve: {reason:?}"),
        };
        assert_ne!(concrete(first), concrete(second));
    }

    #[test]
    fn control_path_expands_the_template() {
        // On a real host the decision depends on `thegn_dir()`'s length and
        // the OS; when sharing is on, the path is the destination and port.
        if let Some(p) = control_path("targe@ageless-studio", 22) {
            assert!(
                p.to_string_lossy()
                    .ends_with("run/ssh-targe@ageless-studio:22"),
                "{}",
                p.display()
            );
            assert_eq!(p.parent(), Some(util::thegn_dir().join("run").as_path()));
        }
        if let Some(p) = control_path("u@h", 2222) {
            assert!(
                p.to_string_lossy().ends_with("run/ssh-u@h:2222"),
                "{}",
                p.display()
            );
        }
    }

    #[test]
    fn ssh_target_base_uses_host_mux() {
        let target = SshTarget::plain("u@h".into(), 22, false);
        let joined = target.ssh_base(true).join(" ");
        // The target goes through the host-aware decision, never `NoHost`.
        let expected = control_mux("u@h", 22);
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

    #[test]
    fn ssh_tagged_read_script_is_explicitly_run_by_posix_shell() {
        let command = tagged_git_path_read_ssh_command("/work tree/marker");
        let script = "if [ -e '/work tree/marker' ] || [ -L '/work tree/marker' ]; then printf P; exec cat -- '/work tree/marker'; else printf A; fi";
        assert_eq!(command, format!("sh -c {}", util::sh_quote(script)));
    }

    #[test]
    fn ssh_atomic_write_script_is_explicitly_run_by_posix_shell() {
        let command = atomic_git_path_write_ssh_command("/work tree/todo", 5);
        let script = "set -C; umask 077; p='/work tree/todo'; t=\"$p.thegn-tmp.$$\"; [ ! -L \"$p\" ] && [ ! -d \"$p\" ] || exit 1; created=0; trap 'if [ \"$created\" = 1 ]; then rm -f -- \"$t\"; fi' 0; trap 'exit 1' HUP INT TERM; : > \"$t\" || exit 1; created=1; set +C; cat > \"$t\" && [ \"$(wc -c < \"$t\")\" -eq 5 ] && mv -f -- \"$t\" \"$p\"";
        assert_eq!(command, format!("sh -c {}", util::sh_quote(script)));
    }

    #[test]
    fn ssh_cas_write_script_is_explicitly_run_by_posix_shell() {
        let command = cas_git_path_write_ssh_command(
            "/work tree/todo",
            7,
            9,
            "/work tree/.git/thegn-git.lock",
            120,
        );
        let script = "set -C; umask 077; l='/work tree/.git/thegn-git.lock'; command -v flock >/dev/null 2>&1 || exit 44; [ ! -L \"$l\" ] || exit 44; exec 9>>\"$l\" || exit 44; [ ! -L \"$l\" ] && [ \"$l\" -ef /dev/fd/9 ] || exit 44; flock -w 120 9 || exit 43; p='/work tree/todo'; e=\"$p.thegn-cas.$$\"; t=\"$p.thegn-tmp.$$\"; [ ! -L \"$p\" ] && [ ! -d \"$p\" ] && [ -e \"$p\" ] || exit 1; ce=0; ct=0; trap 'if [ \"$ce\" = 1 ]; then rm -f -- \"$e\"; fi; if [ \"$ct\" = 1 ]; then rm -f -- \"$t\"; fi' 0; trap 'exit 1' HUP INT TERM; : > \"$e\" || exit 1; ce=1; : > \"$t\" || exit 1; ct=1; set +C; dd bs=1 count=7 2>/dev/null > \"$e\" || exit 1; [ \"$(wc -c < \"$e\")\" -eq 7 ] || exit 1; cat > \"$t\" || exit 1; [ \"$(wc -c < \"$t\")\" -eq 9 ] || exit 1; cmp -s -- \"$e\" \"$p\"; cmp_status=$?; if [ \"$cmp_status\" -eq 1 ]; then exit 42; fi; [ \"$cmp_status\" -eq 0 ] || exit 1; mv -f -- \"$t\" \"$p\"";
        assert_eq!(command, format!("sh -c {}", util::sh_quote(script)));
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_and_cas_short_streams_preserve_the_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("todo");
        std::fs::write(&target, b"original").unwrap();
        let script = atomic_git_path_write_script(target.to_string_lossy().as_ref(), 12);
        let mut child = Command::new("sh")
            .args(["-c", script.as_str()])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"short").unwrap();
        drop(child.stdin.take());
        assert!(!child.wait().unwrap().success());
        assert_eq!(std::fs::read(&target).unwrap(), b"original");

        let lock = dir.path().join("git.lock");
        let script = cas_git_path_write_script(
            target.to_string_lossy().as_ref(),
            8,
            12,
            lock.to_string_lossy().as_ref(),
            1,
        );
        let mut child = Command::new("sh")
            .args(["-c", script.as_str()])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"originalshort").unwrap();
        drop(child.stdin.take());
        assert!(!child.wait().unwrap().success());
        assert_eq!(std::fs::read(&target).unwrap(), b"original");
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
        let error = read_tagged_bounded(command, "oversized", 1, GITLOC_READ_DEADLINE)
            .expect_err("oversized producer must fail");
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
        let command = exclusive_git_path_write_ssh_command("/work tree/todo", 5);
        let script = exclusive_git_path_write_script("/work tree/todo", 5);
        assert!(script.starts_with("set -C; umask 077; p='/work tree/todo'; "));
        assert_eq!(command, format!("sh -c {}", util::sh_quote(&script)));
    }

    /// THE-3530 regression: the exclusive write used to `cat` straight into
    /// the final name, so a transport that dropped mid-stream left a truncated
    /// file there and every later `write_git_path_new` failed AlreadyExists.
    /// Feed the script a short payload (the stream ended early) and check
    /// nothing is published under the final name and no temporary remains.
    #[test]
    fn exclusive_git_path_write_leaves_nothing_when_the_stream_is_cut_short() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("todo");
        let script = exclusive_git_path_write_script(target.to_string_lossy().as_ref(), 10);
        let mut child = Command::new("sh")
            .args(["-c", script.as_str()])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            std::io::Write::write_all(&mut stdin, b"part").unwrap();
        }
        let status = child.wait().unwrap();
        assert!(!status.success(), "a short payload must fail");
        assert!(
            std::fs::symlink_metadata(&target).is_err(),
            "a truncated file was left under the final name"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "the temporary was not removed"
        );

        // The retry the truncated file used to block now succeeds.
        let mut child = Command::new("sh")
            .args(["-c", script.as_str()])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            std::io::Write::write_all(&mut stdin, b"0123456789").unwrap();
        }
        assert!(child.wait().unwrap().success());
        assert_eq!(std::fs::read(&target).unwrap(), b"0123456789");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn exclusive_write_does_not_publish_into_a_raced_in_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("todo");
        let script = exclusive_git_path_write_script(target.to_string_lossy().as_ref(), 5);
        let mut child = Command::new("sh")
            .args(["-c", script.as_str()])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        loop {
            let temp_exists = std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().contains(".thegn-tmp."));
            if temp_exists {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "writer did not reach stdin"
            );
            std::thread::yield_now();
        }
        std::fs::create_dir(&target).unwrap();
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"12345").unwrap();
        drop(child.stdin.take());
        assert_eq!(child.wait().unwrap().code(), Some(73));
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn exclusive_git_path_write_reports_an_existing_name_as_already_exists() {
        let (dir, loc) = provider_repo();
        let target = dir.path().join(".git/raced-exclusive");
        std::fs::write(&target, b"first").unwrap();
        let error = loc
            .write_git_path_new("raced-exclusive", b"second")
            .expect_err("existing name must be refused");
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists, "{error}");
        assert_eq!(std::fs::read(&target).unwrap(), b"first");
    }

    /// THE-3530 regression: a provider/remote gitdir read blocked in
    /// `read_to_end` with no deadline. A remote `cat` on a FIFO with no writer
    /// never returns, so the worker thread hung forever; the read must now
    /// end at its deadline with `TimedOut`.
    #[cfg(unix)]
    #[test]
    fn provider_git_path_read_hung_on_a_fifo_times_out() {
        let (dir, loc) = provider_repo();
        let fifo = dir.path().join(".git/hung-fifo");
        let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        let started = std::time::Instant::now();
        let error = loc
            .read_git_path_checked_within(
                "hung-fifo",
                GIT_PATH_READ_LIMIT,
                Duration::from_millis(500),
            )
            .expect_err("a hung read must time out");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    /// THE-3530 regression: the remote/provider git-path writers blocked in
    /// `Child::wait` with no deadline, so a provider prefix or transport that
    /// never returned hung the worker thread. The shared writer must kill,
    /// reap and report `TimedOut`.
    #[cfg(unix)]
    #[test]
    fn git_path_writer_that_never_exits_times_out_and_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("writer.pid");
        let script = format!(
            "printf '%s' \"$$\" > {}; exec sleep 30",
            util::sh_quote(pid_path.to_string_lossy().as_ref())
        );
        let mut command = Command::new("sh");
        command.args(["-c", script.as_str()]);
        let started = std::time::Instant::now();
        let error = run_git_path_writer(command, b"payload", "hung", Duration::from_millis(500))
            .expect_err("a hung writer must time out");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
        assert!(started.elapsed() < Duration::from_secs(20));
        let pid = std::fs::read_to_string(pid_path).unwrap();
        let alive = Command::new("sh")
            .args(["-c", "kill -0 \"$1\"", "sh", pid.trim()])
            .status()
            .unwrap();
        assert!(!alive.success(), "the timed-out writer is still alive");
    }

    /// THE-3530 regression: `ssh_command` pushed the stored host straight
    /// after the options, and `from_db` accepted any host. A location whose
    /// host is `-oProxyCommand=…` made every control-plane git poll run a
    /// local command. The row must not resolve to a remote, the checked
    /// resolver must refuse it, and the ssh argv must end options before the
    /// destination.
    #[test]
    fn unsafe_ssh_row_stays_remote_for_prune_and_checked_resolution_refuses_it() {
        let hostile = GitLoc::remote_db_string(
            "-oProxyCommand=sh -c 'touch /tmp/pwned'",
            22,
            false,
            "/r/wt",
        );
        let loc = GitLoc::from_db("/host/wt", Some(&hostile));
        // Keep the row classified as remote so prune cannot treat a missing
        // host-side path as a local checkout eligible for deletion.
        assert!(loc.is_remote(), "an unsafe SSH row must remain remote");
        assert!(loc.ssh().is_some());
        assert!(GitLoc::from_checked_lookup("/host/wt", Ok(Some(hostile))).is_err());
        for host in ["", "-oProxyCommand=x", "box evil", "box\nevil"] {
            let row = GitLoc::remote_db_string(host, 22, false, "/r/wt");
            assert!(
                GitLoc::from_db("/host/wt", Some(&row)).is_remote(),
                "{host:?}"
            );
        }
        assert!(remote_home(&SshTarget::plain("-oProxyCommand=x".into(), 22, false)).is_none());

        // A directly built Remote (no DB check) still cannot smuggle an
        // option: `--` precedes the destination.
        let direct = GitLoc::Remote {
            ssh: SshTarget::plain("-oProxyCommand=x".into(), 22, false),
            path: "/r/wt".into(),
        };
        let argv: Vec<String> = direct
            .git_command(&["status"])
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let host_at = argv.iter().position(|a| a == "-oProxyCommand=x").unwrap();
        assert_eq!(argv[host_at - 1], "--", "{argv:?}");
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
            util::sh_join(&[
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
            ]),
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
        assert!(
            argv.last()
                .unwrap()
                .contains("git -C /remote/wt status --short")
        );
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
        assert!(
            last.starts_with("env GIT_EDITOR=: X='a b' git -C /r/wt rebase -i"),
            "{last}"
        );

        let local = GitLoc::from_db("/wt/x", None);
        let cmd = local.git_command_env(&[("GIT_EDITOR", ":")], &["rebase", "-i"]);
        assert_eq!(cmd.get_program().to_string_lossy(), "git");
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
        assert!(last.contains("cd /r/wt && gh pr view"));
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
