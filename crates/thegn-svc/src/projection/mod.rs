//! Worktree **projection** backends — realize the `data` axis of a named
//! environment: make the worktree available where the env runs and keep it
//! coherent. The pure plan (`ProjectionSpec`)
//! is built in core; this layer runs/tears it down, mirroring the vpn seam
//! (core `VpnSpec` / svc `VpnProvider`).
//!
//! Division of labor: `Bind`/`in_env`/`local_exec` need no active projection —
//! the placement or the OCI bind-mount already lands the process in the worktree,
//! so their methods are no-ops. `Sshfs` runs the FUSE mount/unmount (reusing the
//! argv builders on `SshPlacement`). The
//! `sync` mode (changed-files manifest, for file-API-only providers) plugs in here
//! in the sync phase.
//!
//! The subprocess execution is the I/O seam (exercised end-to-end by
//! `test/smoke.sh` / `thegn env up`); the pure plan it consumes is unit-tested
//! in core.

use anyhow::{Result, bail};
use std::fmt::Write as _;
use thegn_core::config::DataMode;
use thegn_core::placement::{Placement, SshPlacement};
use thegn_core::projection::ProjectionSpec;

mod manifest;

/// The result of projecting a worktree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mounted {
    /// The local path a pane should use as its cwd, when the projection relocated
    /// the tree (the sshfs/sync mountpoint). `None` for bind/in-env, where the
    /// placement already cd's into the worktree.
    pub local_cwd: Option<String>,
}

/// One projection backend: bring the worktree's files where the env runs, refresh
/// the delta (sync modes), and tear the projection down.
pub trait ProjectionBackend: Send + Sync {
    fn kind(&self) -> &'static str;
    /// Make the worktree available. Idempotent where the underlying tool allows.
    fn mount(&self, spec: &ProjectionSpec) -> Result<Mounted>;
    /// Push/pull the changed-files delta (sync modes). A no-op for live mounts
    /// (bind/sshfs), which stay coherent without an explicit step.
    fn refresh(&self, spec: &ProjectionSpec) -> Result<()>;
    /// Tear the projection down (unmount / final sync).
    fn unmount(&self, spec: &ProjectionSpec) -> Result<()>;
}

/// Resolve the projection backend for a spec. Returns a concrete dispatcher
/// (the same concrete-wrapper + `match` pattern as `vpn::for_provider`), not a
/// boxed trait object.
pub fn for_data_mode(spec: &ProjectionSpec) -> BuiltinProjection<'_> {
    BuiltinProjection { spec }
}

/// The built-in projection dispatcher: switches on [`ProjectionSpec::mode`].
pub struct BuiltinProjection<'a> {
    spec: &'a ProjectionSpec,
}

impl ProjectionBackend for BuiltinProjection<'_> {
    fn kind(&self) -> &'static str {
        match self.spec.mode {
            DataMode::Sshfs => "sshfs",
            DataMode::Sync => "sync",
            DataMode::LocalExec => "local_exec",
            DataMode::InEnv => "bind",
        }
    }

    fn mount(&self, spec: &ProjectionSpec) -> Result<Mounted> {
        match spec.mode {
            DataMode::Sshfs => mount_sshfs(spec),
            // Initial pull of the remote tree into the local working copy.
            DataMode::Sync => mount_sync(spec),
            // in_env/local_exec: the placement/bind-mount already provides the tree.
            DataMode::InEnv | DataMode::LocalExec => Ok(Mounted::default()),
        }
    }

    fn refresh(&self, spec: &ProjectionSpec) -> Result<()> {
        match spec.mode {
            // Push the local delta back to the remote. (sshfs/bind are live mounts.)
            DataMode::Sync => push_sync(spec),
            DataMode::Sshfs | DataMode::InEnv | DataMode::LocalExec => Ok(()),
        }
    }

    fn unmount(&self, spec: &ProjectionSpec) -> Result<()> {
        match spec.mode {
            DataMode::Sshfs => unmount_sshfs(spec),
            // Final push so local edits are not lost on close.
            DataMode::Sync => push_sync(spec),
            DataMode::InEnv | DataMode::LocalExec => Ok(()),
        }
    }
}

/// Reject an SSH destination (`[user@]host`) that could be parsed as an
/// option, split a diagnostic/argv word, or change the file-transfer operand
/// grammar. IPv6 literals (bracketed or bare) and `user@host` remain valid.
fn validate_transport_host(host: &str) -> Result<()> {
    if !valid_transport_destination(host) {
        bail!(
            "ssh projection host {host:?} must be a [user@]host destination without whitespace, control, path, or operand separators"
        );
    }
    Ok(())
}

fn valid_transport_destination(host: &str) -> bool {
    if host.is_empty() || host.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return false;
    }
    let (user, host_part) = match host.split_once('@') {
        Some((user, host_part)) => (Some(user), host_part),
        None => (None, host),
    };
    if host_part.is_empty() || host_part.contains('@') {
        return false;
    }
    if let Some(user) = user
        && (user.is_empty()
            || user.starts_with('-')
            || user.chars().any(transport_operand_separator))
    {
        return false;
    }
    if host_part.starts_with('-') {
        return false;
    }
    if host_part.starts_with('[') || host_part.ends_with(']') {
        let Some(inner) = host_part
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        else {
            return false;
        };
        return inner.parse::<std::net::Ipv6Addr>().is_ok();
    }
    if host_part
        .chars()
        .any(|ch| matches!(ch, '/' | '\\' | '[' | ']' | '@'))
    {
        return false;
    }
    if host_part.contains(':') {
        return host_part.parse::<std::net::Ipv6Addr>().is_ok();
    }
    true
}

fn transport_operand_separator(ch: char) -> bool {
    matches!(ch, ':' | '/' | '\\' | '[' | ']' | '@')
}

fn mount_sshfs(spec: &ProjectionSpec) -> Result<Mounted> {
    let Placement::Ssh(s) = &spec.placement else {
        bail!("sshfs projection requires an ssh placement");
    };
    validate_transport_host(&s.host)?;
    if !s.extra_args.is_empty() {
        bail!("sshfs projection does not support ssh extra_args");
    }
    manifest::claim_or_verify(spec)?;
    let argv = sshfs_mount_argv_for(s, &spec.remote_dir, &spec.mountpoint);
    run_sshfs_mount(&argv, &spec.mountpoint)?;
    Ok(Mounted {
        local_cwd: Some(spec.mountpoint.clone()),
    })
}

fn sshfs_mount_argv_for(s: &SshPlacement, remote: &str, mountpoint: &str) -> Vec<String> {
    let mut argv = s.sshfs_mount_argv(remote, mountpoint);
    if let Some(config) = &s.ssh_config {
        argv.extend(["-F".into(), config.clone()]);
    }
    if let Some(jump_host) = &s.jump_host {
        argv.extend(["-o".into(), format!("ProxyJump={jump_host}")]);
    }
    argv
}

fn unmount_sshfs(spec: &ProjectionSpec) -> Result<()> {
    let Placement::Ssh(ssh) = &spec.placement else {
        bail!("sshfs projection requires an ssh placement");
    };
    validate_transport_host(&ssh.host)?;
    manifest::verify(spec)?;
    let candidates = spec.legacy_mountpoints();
    let slug_legacy_path = thegn_core::projection::legacy_mountpoint(&ssh.host, &spec.remote_dir);
    let legacy_paths: Vec<_> = candidates
        .into_iter()
        .filter(|path| is_legacy_unmount_candidate(std::fs::symlink_metadata(path)))
        .collect();
    let plan = sshfs_unmount_plan(spec, &legacy_paths);
    let primary_result = run_unmount_bounded(&plan[0]);

    let mut slug_legacy_succeeded = false;
    let mut v1_legacy_succeeded = false;
    for (legacy_path, legacy_argv) in legacy_paths.iter().zip(plan.iter().skip(1)) {
        match run_unmount_bounded(legacy_argv) {
            Ok(()) => {
                if slug_legacy_path
                    .as_ref()
                    .is_some_and(|slug_path| slug_path == legacy_path)
                {
                    slug_legacy_succeeded = true;
                } else {
                    v1_legacy_succeeded = true;
                }
                if let Err(error) = std::fs::remove_dir(legacy_path) {
                    tracing::debug!(%error, path = %legacy_path, "could not remove empty legacy sshfs mountpoint");
                }
            }
            Err(error) => {
                tracing::debug!(%error, path = %legacy_path, "could not unmount legacy sshfs mountpoint");
            }
        }
    }

    finish_sshfs_unmount(
        spec,
        primary_result,
        slug_legacy_succeeded,
        v1_legacy_succeeded,
    )
}

/// A legacy path is worth an unmount attempt when it is a real directory or a
/// dead FUSE root: `lstat` on a mount whose sshfs daemon died fails with
/// `ENOTCONN`, and that stale mount is exactly the one that needs `fusermount`.
fn is_legacy_unmount_candidate(metadata: std::io::Result<std::fs::Metadata>) -> bool {
    match metadata {
        Ok(metadata) => metadata.is_dir() && !metadata.file_type().is_symlink(),
        Err(error) => error.kind() == std::io::ErrorKind::NotConnected,
    }
}

fn finish_sshfs_unmount(
    spec: &ProjectionSpec,
    primary_result: Result<()>,
    slug_legacy_succeeded: bool,
    v1_legacy_succeeded: bool,
) -> Result<()> {
    match primary_result {
        Ok(()) => Ok(()),
        Err(error) if slug_legacy_succeeded => {
            tracing::warn!(
                %error,
                mountpoint = %spec.mountpoint,
                "primary sshfs unmount failed but legacy unmount succeeded"
            );
            Ok(())
        }
        Err(error) if v1_legacy_succeeded => {
            tracing::debug!(
                mountpoint = %spec.mountpoint,
                "v1 legacy sshfs unmount succeeded but does not replace primary unmount"
            );
            Err(error)
        }
        Err(error) => Err(error),
    }
}

fn sshfs_unmount_plan(spec: &ProjectionSpec, legacy_paths: &[String]) -> Vec<Vec<String>> {
    let mut plan = vec![SshPlacement::sshfs_unmount_argv(&spec.mountpoint)];
    plan.extend(
        legacy_paths
            .iter()
            .map(|path| SshPlacement::sshfs_unmount_argv(path)),
    );
    plan
}

/// Reap old slug-only SSHFS projection directories once at startup. Unmount is
/// non-lazy and removal only succeeds for an empty directory.
pub fn reap_legacy_mounts(mounts_dir: &std::path::Path) -> usize {
    let mounted = match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(text) => Some(thegn_core::projection::sshfs_mountpoints_from_mountinfo(
            &text,
        )),
        Err(error) => {
            tracing::debug!(%error, "could not read process mountinfo for legacy projection reaper");
            None
        }
    };
    reap_legacy_mounts_with(mounts_dir, mounted.as_ref(), run_unmount_bounded)
}

fn reap_legacy_mounts_with(
    mounts_dir: &std::path::Path,
    mounted: Option<&std::collections::BTreeSet<String>>,
    mut run_unmount: impl FnMut(&[String]) -> Result<()>,
) -> usize {
    let (scan_dir, mounted) = match std::fs::canonicalize(mounts_dir) {
        Ok(canonical_dir) => (canonical_dir, mounted),
        Err(error) => {
            tracing::debug!(%error, path = %mounts_dir.display(), "could not resolve legacy projection mounts directory");
            (mounts_dir.to_path_buf(), None)
        }
    };
    let entries = match std::fs::read_dir(&scan_dir) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::debug!(%error, path = %scan_dir.display(), "could not scan legacy projection mounts");
            return 0;
        }
    };
    let mut reaped = 0;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::debug!(%error, path = %scan_dir.display(), "could not read projection mount entry");
                continue;
            }
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !thegn_core::projection::is_legacy_mount_component(&name) {
            continue;
        }
        let path = entry.path();
        let path_string = path.to_string_lossy().into_owned();
        let is_mounted = mounted.map(|mounts| mounts.contains(&path_string));
        let (is_real_dir, is_empty) = if is_mounted == Some(true) {
            // lstat on a dead FUSE root can block; mountinfo is sufficient to
            // identify this path for a non-lazy unmount attempt.
            (false, false)
        } else {
            let is_real_dir = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata.is_dir(),
                Err(error) => {
                    tracing::debug!(%error, path = %path.display(), "could not inspect legacy projection mount");
                    continue;
                }
            };
            let is_empty = if is_real_dir {
                match std::fs::read_dir(&path) {
                    Ok(mut entries) => match entries.next() {
                        None => true,
                        Some(Ok(_)) => false,
                        Some(Err(error)) => {
                            tracing::debug!(%error, path = %path.display(), "could not inspect legacy projection contents");
                            false
                        }
                    },
                    Err(error) => {
                        tracing::debug!(%error, path = %path.display(), "could not inspect legacy projection contents");
                        false
                    }
                }
            } else {
                false
            };
            (is_real_dir, is_empty)
        };
        match thegn_core::projection::legacy_reap_action(is_mounted, is_real_dir, is_empty) {
            thegn_core::projection::LegacyReap::Skip => continue,
            thegn_core::projection::LegacyReap::RemoveOnly => match std::fs::remove_dir(&path) {
                Ok(()) => reaped += 1,
                Err(error) => {
                    tracing::debug!(%error, path = %path.display(), "could not remove empty legacy projection mountpoint")
                }
            },
            thegn_core::projection::LegacyReap::Unmount => {
                match run_unmount(&SshPlacement::sshfs_unmount_argv(&path_string)) {
                    Ok(()) => match std::fs::remove_dir(&path) {
                        Ok(()) => reaped += 1,
                        Err(error) => {
                            tracing::debug!(%error, path = %path.display(), "could not remove empty legacy projection mountpoint")
                        }
                    },
                    Err(error) => {
                        tracing::debug!(%error, path = %path.display(), "could not unmount legacy projection mountpoint")
                    }
                }
            }
        }
    }
    reaped
}

const UNMOUNT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn run_unmount_bounded(argv: &[String]) -> Result<()> {
    run_unmount_with_timeout(argv, UNMOUNT_TIMEOUT)
}

fn run_unmount_with_timeout(argv: &[String], timeout: std::time::Duration) -> Result<()> {
    run_bounded(argv, timeout)
}

/// A typed failure from a bounded projection transport.
#[derive(Debug)]
pub struct TransportError {
    pub program: String,
    pub error: thegn_proc::ProcError,
    pub timeout: std::time::Duration,
    pub stderr_tail: String,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match &self.error {
            thegn_proc::ProcError::TimedOut => {
                format!("timed out after {}s", self.timeout.as_secs_f64())
            }
            error => error.to_string(),
        };
        write!(formatter, "{} failed: {reason}", self.program)?;
        if !self.stderr_tail.is_empty() {
            write!(formatter, ": {}", self.stderr_tail)?;
        }
        Ok(())
    }
}

impl std::error::Error for TransportError {}

/// Process-global quit latch: set once by the host at shutdown so in-flight mount and
/// refresh transports stop promptly. Unmount and rollback never observe it.
static PROJECTION_SHUTDOWN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Cancel every in-flight mount/refresh transport (quit only; never reset).
pub fn cancel_for_shutdown() {
    PROJECTION_SHUTDOWN.store(true, std::sync::atomic::Ordering::Release);
}

/// Never-cancel run, used by unmount and rollback so a security-sensitive teardown
/// finishes within its own deadline.
fn run_bounded(argv: &[String], timeout: std::time::Duration) -> Result<()> {
    let never = std::sync::atomic::AtomicBool::new(false);
    run_bounded_with(argv, timeout, &never)
}

fn run_bounded_with(
    argv: &[String],
    timeout: std::time::Duration,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    if argv.is_empty() {
        bail!("empty projection argv");
    }
    if !crate::plugin::proc::bounded_group_termination_supported() {
        bail!(
            concat!(
                "{} failed: this platform cannot bound the projection transport's ",
                "process tree; refusing to start it"
            ),
            argv[0]
        );
    }
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    let limits = thegn_proc::Limits {
        stderr: thegn_proc::Stream::Tail {
            cap: STDERR_TAIL_BYTES,
        },
        ..thegn_proc::Limits::silent(timeout)
    };
    let run = thegn_proc::run(&mut command, &limits, cancelled);
    let Some(error) = run.error() else {
        return Ok(());
    };
    let stderr_tail = diagnostic_stderr_tail(&run.stderr.bytes);
    Err(anyhow::Error::new(TransportError {
        program: argv[0].clone(),
        error,
        timeout,
        stderr_tail,
    }))
}

/// Longest stderr tail a transport error carries.
const STDERR_TAIL_BYTES: usize = 4096;

/// Keep remote transport diagnostics single-line and terminal-safe: invalid
/// UTF-8 is replaced by the lossy decoder and every control or format
/// character (including newlines and tabs) becomes U+FFFD. Replacing controls
/// with a non-space also stops sanitized text from manufacturing a rollback
/// classification phrase such as `not mounted`. A replacement is longer than
/// what it replaces, so the result is cut to [`STDERR_TAIL_BYTES`] again.
fn diagnostic_stderr_tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    for ch in text.trim().chars() {
        if ch.is_control() || thegn_core::pipeline_report::is_format_control(ch) {
            out.push('\u{fffd}');
        } else {
            out.push(ch);
        }
    }
    let start = out.ceil_char_boundary(out.len().saturating_sub(STDERR_TAIL_BYTES));
    out.split_off(start)
}

/// Planner value for a slow ssh handshake plus FUSE setup, not a measured ceiling.
const SSHFS_MOUNT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

fn run_sshfs_mount(argv: &[String], mountpoint: &str) -> Result<()> {
    run_mount_bounded_with(argv, SSHFS_MOUNT_TIMEOUT, &PROJECTION_SHUTDOWN, || {
        run_unmount_bounded(&SshPlacement::sshfs_unmount_argv(mountpoint))
    })
}

#[cfg(test)]
fn run_mount_bounded(
    argv: &[String],
    timeout: std::time::Duration,
    rollback: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let never = std::sync::atomic::AtomicBool::new(false);
    run_mount_bounded_with(argv, timeout, &never, rollback)
}

fn run_mount_bounded_with(
    argv: &[String],
    timeout: std::time::Duration,
    cancel: &std::sync::atomic::AtomicBool,
    rollback: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if argv.is_empty() {
        bail!("empty projection argv");
    }
    if !crate::plugin::proc::bounded_group_termination_supported() {
        bail!(
            "{} failed: this platform cannot bound the mount's process tree; refusing to start it",
            argv[0]
        );
    }
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    let limits = thegn_proc::Limits {
        leader_exit: thegn_proc::LeaderExit::Detach,
        stderr: thegn_proc::Stream::Tail {
            cap: STDERR_TAIL_BYTES,
        },
        ..thegn_proc::Limits::silent(timeout)
    };
    let run = thegn_proc::run(&mut command, &limits, cancel);
    let stderr_tail = diagnostic_stderr_tail(&run.stderr.bytes);
    let Some(error) = run.error() else {
        return Ok(());
    };
    if matches!(
        &error,
        thegn_proc::ProcError::TimedOut | thegn_proc::ProcError::Cancelled
    ) {
        // Roll back (never-cancel unmount) so a half-made mount does not linger.
        let mut stderr_tail = stderr_tail;
        if let Err(rollback_error) = rollback()
            && !rollback_means_not_mounted(&rollback_error)
        {
            write!(
                stderr_tail,
                "; rollback unmount also failed: {rollback_error}"
            )
            .expect("writing to String cannot fail");
        }
        return Err(anyhow::Error::new(TransportError {
            program: argv[0].clone(),
            error,
            timeout,
            stderr_tail,
        }));
    }
    Err(anyhow::Error::new(TransportError {
        program: argv[0].clone(),
        error,
        timeout,
        stderr_tail,
    }))
}

fn rollback_means_not_mounted(error: &anyhow::Error) -> bool {
    if let Some(transport) = error.downcast_ref::<TransportError>() {
        return matches!(&transport.error, thegn_proc::ProcError::NonZero(_))
            && not_mounted_text(&transport.stderr_tail);
    }
    not_mounted_text(&format!("{error:#}"))
}

fn not_mounted_text(text: &str) -> bool {
    let message = text.to_ascii_lowercase();
    message.contains("not mounted") || message.contains("not found in /etc/mtab")
}

/// Planner value for large pulls over slow links, not a measured ceiling.
const RSYNC_PULL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Planner value for large pushes over slow links, not a measured ceiling.
const RSYNC_PUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

fn run_rsync_pull(argv: &[String]) -> Result<()> {
    run_bounded_with(argv, RSYNC_PULL_TIMEOUT, &PROJECTION_SHUTDOWN)
}

fn run_rsync_push(argv: &[String]) -> Result<()> {
    run_bounded_with(argv, RSYNC_PUSH_TIMEOUT, &PROJECTION_SHUTDOWN)
}

/// `rsync -e` transport flag carrying the placement's ssh knobs.
fn rsync_ssh_opt(s: &SshPlacement) -> Vec<String> {
    let mut ssh = vec!["ssh".to_string(), "-o".into(), "BatchMode=yes".into()];
    if s.port != 22 {
        ssh.extend(["-p".into(), s.port.to_string()]);
    }
    if let Some(config) = &s.ssh_config {
        ssh.extend(["-F".into(), config.clone()]);
    }
    if let Some(jump_host) = &s.jump_host {
        ssh.extend(["-J".into(), jump_host.clone()]);
    }
    if let Some(id) = &s.identity {
        ssh.extend(["-i".into(), id.clone()]);
    }
    ssh.extend(s.extra_args.iter().cloned());
    let command = ssh
        .iter()
        .map(|arg| rsync_rsh_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    vec!["-e".into(), command]
}

/// Quote one word of an `rsync -e` command. rsync splits that string itself
/// (no shell): words break on spaces, `'`/`"` group, and a doubled quote
/// character inside a quoted run is a literal quote. Backslash is not special,
/// so POSIX `'\''` escaping would leave an unterminated quote.
fn rsync_rsh_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c))
    {
        return arg.to_string();
    }
    let quote = if arg.starts_with('\'') { '"' } else { '\'' };
    let doubled = format!("{quote}{quote}");
    format!("{quote}{}{quote}", arg.replace(quote, &doubled))
}

/// `host:remote_dir/` (trailing slash → sync directory *contents*).
fn rsync_remote(s: &SshPlacement, remote_dir: &str) -> String {
    format!(
        "{}:{}/",
        s.file_transfer_host(),
        remote_dir.trim_end_matches('/')
    )
}

/// Local working-copy dir as `path/` (trailing slash, contents).
fn local_dir(mountpoint: &str) -> String {
    format!("{}/", mountpoint.trim_end_matches('/'))
}

/// Reference `sync` projection: stage the initial pull before replacing the
/// empty local working copy, so a failed `--delete` mirror cannot damage the
/// live tree. An existing working copy is never re-pulled in place: without a
/// durable sync baseline, the local tree cannot be distinguished from stale
/// cache or edits, and an editor may write while a transfer is running.
fn mount_sync(spec: &ProjectionSpec) -> Result<Mounted> {
    mount_sync_with(spec, run_rsync_pull)
}

fn mount_sync_with(
    spec: &ProjectionSpec,
    run: impl FnOnce(&[String]) -> Result<()>,
) -> Result<Mounted> {
    let Placement::Ssh(s) = &spec.placement else {
        bail!("sync projection requires an ssh placement");
    };
    validate_transport_host(&s.host)?;
    let was_claimed = std::fs::symlink_metadata(manifest::manifest_path(spec)).is_ok();
    manifest::claim_or_verify(spec)?;

    let mountpoint = std::path::Path::new(&spec.mountpoint);
    let mut entries = std::fs::read_dir(mountpoint).map_err(|error| {
        anyhow::anyhow!(
            "could not inspect projection mountpoint {}: {error}",
            mountpoint.display()
        )
    })?;
    if was_claimed {
        let paths = projection_paths(mountpoint)?;
        let listed_paths = if paths.is_empty() {
            "(working copy is empty; concurrent writes cannot be excluded)".to_owned()
        } else {
            format_projection_paths(&paths)
        };
        bail!(
            "refusing to re-pull sync projection {} because its working copy cannot be verified safely; local paths: {listed_paths}",
            spec.mountpoint
        );
    }
    if entries.next().is_some() {
        let paths = projection_paths(mountpoint)?;
        let listed_paths = if paths.is_empty() {
            "(working copy changed during inspection)".to_owned()
        } else {
            format_projection_paths(&paths)
        };
        bail!(
            "refusing to pull sync projection {} into a non-empty working copy; local paths: {listed_paths}",
            spec.mountpoint
        );
    }

    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)
        .map_err(|error| anyhow::anyhow!("could not generate projection staging name: {error}"))?;
    let generation = nonce
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let parent = mountpoint.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "mountpoint {} has no parent directory",
            mountpoint.display()
        )
    })?;
    let name = mountpoint
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("mountpoint {} has no file name", mountpoint.display()))?
        .to_string_lossy();
    let staging = parent.join(format!("{name}.thegn-stage-{generation}"));
    let old = parent.join(format!("{name}.thegn-old-{generation}"));
    std::fs::create_dir(&staging).map_err(|error| {
        anyhow::anyhow!(
            "could not create fresh projection staging directory {}: {error}",
            staging.display()
        )
    })?;
    if let Err(error) = thegn_core::fsperm::ensure_private_dir(&staging) {
        cleanup_projection_dir(&staging, "staging directory after permission failure");
        return Err(anyhow::anyhow!(
            "could not secure projection staging directory {}: {error}",
            staging.display()
        ));
    }

    let mut argv = vec!["rsync".into(), "-az".into(), "--delete".into()];
    argv.extend(rsync_ssh_opt(s));
    argv.push(rsync_remote(s, &spec.remote_dir));
    argv.push(local_dir(&staging.to_string_lossy()));
    if let Err(error) = run(&argv) {
        cleanup_projection_dir(&staging, "staging directory after failed pull");
        return Err(error);
    }

    let staging_meta = std::fs::symlink_metadata(&staging).map_err(|error| {
        anyhow::anyhow!(
            "could not verify projection staging directory {}: {error}",
            staging.display()
        )
    });
    match staging_meta {
        Ok(metadata)
            if metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && thegn_core::fsperm::owned_by_current_user(&metadata) => {}
        Ok(_) => {
            cleanup_projection_dir(&staging, "untrusted staging directory");
            bail!(
                "projection staging path {} is not a real directory owned by the current user",
                staging.display()
            );
        }
        Err(error) => {
            cleanup_projection_dir(&staging, "unverifiable staging directory");
            return Err(error);
        }
    }

    if let Err(error) = std::fs::rename(mountpoint, &old) {
        cleanup_projection_dir(&staging, "staging directory after failed swap");
        return Err(anyhow::anyhow!(
            "could not move current projection {} aside: {error}",
            mountpoint.display()
        ));
    }
    if let Err(error) = std::fs::rename(&staging, mountpoint) {
        let restore = std::fs::rename(&old, mountpoint);
        cleanup_projection_dir(&staging, "staging directory after failed promotion");
        return match restore {
            Ok(()) => Err(anyhow::anyhow!(
                "could not promote projection staging directory {}: {error}",
                staging.display()
            )),
            Err(restore_error) => Err(anyhow::anyhow!(
                "could not promote projection staging directory {}: {error}; could not restore previous projection {}: {restore_error}",
                staging.display(),
                mountpoint.display()
            )),
        };
    }
    // The displaced mountpoint was empty when inspected, but the pull can run
    // for minutes; anything written there since (a concurrent launch's
    // in-place pull and edits) must not be deleted recursively.
    if let Err(error) = std::fs::remove_dir(&old) {
        tracing::warn!(
            path = %old.display(),
            %error,
            "previous projection directory is no longer empty; left in place for recovery"
        );
    }

    Ok(Mounted {
        local_cwd: Some(spec.mountpoint.clone()),
    })
}

const MAX_PROJECTION_WALK_PATHS: usize = 64;
const MAX_PROJECTION_WALK_DEPTH: usize = 32;
const MAX_PROJECTION_LISTED_PATHS: usize = 16;
const MAX_PROJECTION_LISTED_CHARS: usize = 512;

fn projection_paths(root: &std::path::Path) -> Result<Vec<String>> {
    fn collect(
        root: &std::path::Path,
        dir: &std::path::Path,
        depth: usize,
        paths: &mut Vec<String>,
    ) -> Result<()> {
        if depth > MAX_PROJECTION_WALK_DEPTH || paths.len() >= MAX_PROJECTION_WALK_PATHS {
            return Ok(());
        }
        for entry in std::fs::read_dir(dir).map_err(|error| {
            anyhow::anyhow!(
                "could not inspect sync working copy {}: {error}",
                format_projection_path(dir)
            )
        })? {
            let entry = entry.map_err(|error| {
                anyhow::anyhow!(
                    "could not inspect sync working copy {}: {error}",
                    format_projection_path(dir)
                )
            })?;
            if paths.len() >= MAX_PROJECTION_WALK_PATHS {
                break;
            }
            let path = entry.path();
            let relative = path.strip_prefix(root).map_err(|error| {
                anyhow::anyhow!("could not make sync working-copy path relative: {error}")
            })?;
            paths.push(relative.display().to_string());
            let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
                anyhow::anyhow!(
                    "could not inspect sync working-copy path {}: {error}",
                    format_projection_path(&path)
                )
            })?;
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                collect(root, &path, depth + 1, paths)?;
            }
        }
        Ok(())
    }

    let mut paths = Vec::new();
    collect(root, root, 0, &mut paths)?;
    paths.sort();
    Ok(paths)
}

fn push_terminal_safe(out: &mut String, ch: char) {
    if ch.is_control() || thegn_core::pipeline_report::is_format_control(ch) {
        out.push('\u{fffd}');
    } else {
        out.push(ch);
    }
}

/// Render one remote-derived path for a bounded, terminal-safe diagnostic.
fn format_projection_path(path: &std::path::Path) -> String {
    let text = path.to_string_lossy();
    let mut out = String::new();
    let mut truncated = false;
    for (chars, ch) in text.chars().enumerate() {
        if chars >= MAX_PROJECTION_LISTED_CHARS {
            truncated = true;
            break;
        }
        push_terminal_safe(&mut out, ch);
    }
    if truncated {
        out.push_str("...");
    }
    out
}

/// Render a bounded, terminal-safe list of working-copy paths for a refusal
/// diagnostic; path names come from a remote tree and can carry controls.
fn format_projection_paths(paths: &[String]) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    let mut truncated = false;
    for (index, path) in paths.iter().enumerate() {
        if index >= MAX_PROJECTION_LISTED_PATHS {
            truncated = true;
            break;
        }
        if index > 0 {
            if chars + 2 > MAX_PROJECTION_LISTED_CHARS {
                truncated = true;
                break;
            }
            out.push_str(", ");
            chars += 2;
        }
        for ch in path.chars() {
            if chars >= MAX_PROJECTION_LISTED_CHARS {
                truncated = true;
                break;
            }
            push_terminal_safe(&mut out, ch);
            chars += 1;
        }
        if truncated {
            break;
        }
    }
    if truncated {
        out.push_str(", ...");
    }
    out
}

fn cleanup_projection_dir(path: &std::path::Path, description: &str) {
    if let Err(error) = std::fs::remove_dir_all(path) {
        tracing::warn!(path = %path.display(), %error, "could not remove {description}");
    }
}

/// Push the local working copy back to the remote (no `--delete`: never reaches
/// in and removes remote files the local copy lacks).
fn push_sync(spec: &ProjectionSpec) -> Result<()> {
    push_sync_with(spec, run_rsync_push)
}

fn push_sync_with(spec: &ProjectionSpec, run: impl FnOnce(&[String]) -> Result<()>) -> Result<()> {
    let Placement::Ssh(s) = &spec.placement else {
        bail!("sync projection requires an ssh placement");
    };
    validate_transport_host(&s.host)?;
    manifest::verify(spec)?;
    ensure_pushable_working_copy(spec)?;
    let mut argv = vec!["rsync".into(), "-az".into()];
    argv.extend(rsync_ssh_opt(s));
    argv.push(local_dir(&spec.mountpoint));
    argv.push(rsync_remote(s, &spec.remote_dir));
    run(&argv)
}

fn ensure_pushable_working_copy(spec: &ProjectionSpec) -> Result<()> {
    let mountpoint = std::path::Path::new(&spec.mountpoint);
    match std::fs::symlink_metadata(mountpoint) {
        Ok(metadata)
            if metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && thegn_core::fsperm::owned_by_current_user(&metadata) =>
        {
            Ok(())
        }
        Ok(_) => bail!(
            "refusing to push projection {}: working copy is not a real directory owned by the current user",
            mountpoint.display()
        ),
        Err(error) => bail!(
            "refusing to push projection {}: working copy cannot be inspected: {error}",
            mountpoint.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use thegn_core::placement::{SshPlacement, TransportKind};
    use tracing::field::{Field, Visit};
    use tracing::span;
    use tracing::{Event, Level, Metadata, Subscriber};

    #[derive(Clone, Default)]
    struct CapturedWarnings(Arc<Mutex<Vec<BTreeMap<String, String>>>>);

    impl CapturedWarnings {
        fn records(&self) -> Vec<BTreeMap<String, String>> {
            self.0.lock().unwrap().clone()
        }
    }

    struct FieldVisitor(BTreeMap<String, String>);

    impl Visit for FieldVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0
                .insert(field.name().to_string(), format!("{value:?}"));
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }
    }

    impl Subscriber for CapturedWarnings {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }

        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

        fn event(&self, event: &Event<'_>) {
            if event.metadata().level() == &Level::WARN {
                let mut fields = FieldVisitor(BTreeMap::new());
                event.record(&mut fields);
                self.0.lock().unwrap().push(fields.0);
            }
        }

        fn enter(&self, _: &span::Id) {}

        fn exit(&self, _: &span::Id) {}
    }

    fn spec(mode: DataMode, placement: Placement) -> ProjectionSpec {
        let mountpoint = match &placement {
            Placement::Ssh(ssh) => thegn_core::projection::mountpoint(ssh, "/srv/work"),
            _ => "/tmp/tg-mount".into(),
        };
        ProjectionSpec {
            environment_name: "default".into(),
            mode,
            placement,
            remote_dir: "/srv/work".into(),
            mountpoint,
        }
    }
    fn ssh() -> Placement {
        Placement::Ssh(SshPlacement::plain(
            "dev-box".into(),
            22,
            false,
            TransportKind::Ssh,
        ))
    }

    #[test]
    fn kind_dispatch_matches_mode() {
        assert_eq!(for_data_mode(&spec(DataMode::Sshfs, ssh())).kind(), "sshfs");
        assert_eq!(for_data_mode(&spec(DataMode::Sync, ssh())).kind(), "sync");
        assert_eq!(
            for_data_mode(&spec(DataMode::InEnv, Placement::Local)).kind(),
            "bind"
        );
        assert_eq!(
            for_data_mode(&spec(DataMode::LocalExec, Placement::Local)).kind(),
            "local_exec"
        );
    }

    #[test]
    fn sync_without_ssh_placement_errors() {
        let s = spec(DataMode::Sync, Placement::Local);
        let b = for_data_mode(&s);
        assert!(b.mount(&s).is_err());
        assert!(b.refresh(&s).is_err());
    }

    #[test]
    fn rsync_builders_carry_ssh_knobs_and_trailing_slashes() {
        use thegn_core::placement::SshPlacement;
        let mut p = SshPlacement::plain("dev-box".into(), 2222, false, TransportKind::Ssh);
        p.identity = Some("/k/id".into());
        assert_eq!(
            rsync_ssh_opt(&p),
            vec!["-e", "ssh -o BatchMode=yes -p 2222 -i /k/id"]
        );
        assert_eq!(rsync_remote(&p, "/srv/work/"), "dev-box:/srv/work/");
        assert_eq!(local_dir("/tmp/m/"), "/tmp/m/");
        // Default port omits -p.
        let q = SshPlacement::plain("h".into(), 22, false, TransportKind::Ssh);
        assert_eq!(rsync_ssh_opt(&q), vec!["-e", "ssh -o BatchMode=yes"]);
    }

    #[test]
    fn rsync_remote_brackets_ipv6_host() {
        let p = SshPlacement::plain("me@2001:db8::7".into(), 2222, false, TransportKind::Ssh);
        assert_eq!(
            rsync_remote(&p, "/srv/work/"),
            "me@[2001:db8::7]:/srv/work/"
        );
    }

    #[test]
    fn rsync_ssh_opt_carries_config_and_jump_host() {
        let mut placement = SshPlacement::plain("dev-box".into(), 22, false, TransportKind::Ssh);
        placement.ssh_config = Some("/cfg".into());
        placement.jump_host = Some("bastion".into());

        assert_eq!(
            rsync_ssh_opt(&placement),
            vec!["-e", "ssh -o BatchMode=yes -F /cfg -J bastion"]
        );
    }

    #[test]
    fn rsync_ssh_opt_quotes_identity_and_appends_extra_args() {
        let mut placement = SshPlacement::plain("dev-box".into(), 22, false, TransportKind::Ssh);
        placement.identity = Some("/k/my id".into());
        placement.extra_args = vec!["-v".into()];

        assert_eq!(
            rsync_ssh_opt(&placement),
            vec!["-e", "ssh -o BatchMode=yes -i '/k/my id' -v"]
        );
    }

    /// Mirror of rsync's own `-e` splitter (main.c `do_cmd`): spaces separate
    /// words, `'`/`"` group, a doubled quote inside a quoted run is literal,
    /// and an unterminated quote is a syntax error.
    fn rsync_split_rsh(cmd: &str) -> Result<Vec<String>, char> {
        let bytes: Vec<char> = cmd.chars().collect();
        let mut words = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == ' ' {
                index += 1;
                continue;
            }
            let mut word = String::new();
            let mut in_quote: Option<char> = None;
            while index < bytes.len() && (bytes[index] != ' ' || in_quote.is_some()) {
                let c = bytes[index];
                if c == '\'' || c == '"' {
                    match in_quote {
                        None => {
                            in_quote = Some(c);
                            index += 1;
                            continue;
                        }
                        Some(q) if q == c => {
                            index += 1;
                            if bytes.get(index) != Some(&q) {
                                in_quote = None;
                                continue;
                            }
                        }
                        Some(_) => {}
                    }
                }
                word.push(bytes[index]);
                index += 1;
            }
            if let Some(q) = in_quote {
                return Err(q);
            }
            words.push(word);
        }
        Ok(words)
    }

    #[test]
    fn rsync_ssh_opt_round_trips_quotes_through_rsyncs_splitter() {
        let mut placement = SshPlacement::plain("dev-box".into(), 22, false, TransportKind::Ssh);
        placement.identity = Some("/home/o'brien/my id".into());
        placement.ssh_config = Some("/cfg/\"x\"".into());
        placement.extra_args = vec!["-o".into(), "ProxyCommand=a\\b c".into()];

        let opt = rsync_ssh_opt(&placement);
        let words = rsync_split_rsh(&opt[1]).expect("rsync accepts the -e command");
        assert_eq!(
            words,
            vec![
                "ssh",
                "-o",
                "BatchMode=yes",
                "-F",
                "/cfg/\"x\"",
                "-i",
                "/home/o'brien/my id",
                "-o",
                "ProxyCommand=a\\b c",
            ]
        );
    }

    /// Mirror Apple's openrsync `-e` parser, which requires a nonempty first
    /// quoted run before it advances the argument walker.
    fn openrsync_split_rsh(cmd: &str) -> Result<Vec<String>, char> {
        if cmd.contains("'''") {
            return Err('\'');
        }
        rsync_split_rsh(cmd)
    }

    #[test]
    fn leading_apostrophe_identity_round_trips_through_both_rsync_parsers() {
        let mut placement = SshPlacement::plain("dev-box".into(), 22, false, TransportKind::Ssh);
        placement.identity = Some("'backup key".into());

        let argv = rsync_ssh_opt(&placement);
        assert_eq!(argv[0], "-e");
        let expected = vec!["ssh", "-o", "BatchMode=yes", "-i", "'backup key"];
        assert_eq!(
            rsync_split_rsh(&argv[1]).expect("Samba rsync accepts -e"),
            expected
        );
        assert_eq!(
            openrsync_split_rsh(&argv[1]).expect("Apple openrsync accepts -e"),
            expected
        );
        assert!(argv[1].contains("\"'backup key\""));
    }

    #[test]
    fn rsync_ssh_opt_disables_interactive_prompts() {
        let placement = SshPlacement::plain("dev-box".into(), 22, false, TransportKind::Ssh);

        assert_eq!(
            rsync_ssh_opt(&placement),
            vec!["-e", "ssh -o BatchMode=yes"]
        );
    }

    #[test]
    fn sshfs_mount_argv_carries_config_and_jump_host() {
        let mut placement = SshPlacement::plain("dev-box".into(), 22, false, TransportKind::Ssh);
        placement.ssh_config = Some("/cfg".into());
        placement.jump_host = Some("bastion".into());
        let argv = sshfs_mount_argv_for(&placement, "/srv/work", "/tmp/mount");

        assert!(
            argv.windows(2)
                .any(|pair| pair[0] == "-F" && pair[1] == "/cfg")
        );
        assert!(
            argv.windows(2)
                .any(|pair| pair[0] == "-o" && pair[1] == "ProxyJump=bastion")
        );

        let plain = SshPlacement::plain("dev-box".into(), 22, false, TransportKind::Ssh);
        assert_eq!(
            sshfs_mount_argv_for(&plain, "/srv/work", "/tmp/mount"),
            plain.sshfs_mount_argv("/srv/work", "/tmp/mount")
        );
    }

    #[test]
    fn projection_sshfs_operand_brackets_ipv6_host() {
        let placement =
            SshPlacement::plain("me@[2001:db8::7]".into(), 2222, false, TransportKind::Ssh);
        let argv = sshfs_mount_argv_for(&placement, "/srv/work", "/tmp/mount");
        assert_eq!(argv[1], "me@[2001:db8::7]:/srv/work");
    }

    #[test]
    fn sshfs_extra_args_fail_before_creating_mountpoint_or_spawning() {
        let temp = tempfile::tempdir().unwrap();
        let mut placement = match ssh() {
            Placement::Ssh(placement) => placement,
            _ => unreachable!(),
        };
        placement.extra_args = vec!["-v".into()];
        let mut projection = spec(DataMode::Sshfs, Placement::Ssh(placement));
        let mountpoint = temp.path().join("mount");
        projection.mountpoint = mountpoint.to_str().unwrap().to_string();

        let error = for_data_mode(&projection).mount(&projection).unwrap_err();

        assert!(error.to_string().contains("extra_args"));
        assert!(!mountpoint.exists());
    }

    #[test]
    fn in_env_mount_unmount_are_noops() {
        let s = spec(DataMode::InEnv, Placement::Local);
        let b = for_data_mode(&s);
        assert_eq!(b.mount(&s).unwrap(), Mounted::default());
        assert!(b.refresh(&s).is_ok());
        assert!(b.unmount(&s).is_ok());
    }

    #[test]
    fn sshfs_without_ssh_placement_errors() {
        let s = spec(DataMode::Sshfs, Placement::Local);
        let b = for_data_mode(&s);
        assert!(b.mount(&s).is_err());
    }

    #[test]
    fn sshfs_unmount_plan_keeps_primary_and_adds_legacy_only_when_present() {
        let s = spec(DataMode::Sshfs, ssh());
        let primary = SshPlacement::sshfs_unmount_argv(&s.mountpoint);
        let without_legacy = sshfs_unmount_plan(&s, &[]);
        assert_eq!(without_legacy, vec![primary.clone()]);

        let legacy_paths = s.legacy_mountpoints();
        let with_legacy = sshfs_unmount_plan(&s, &legacy_paths);
        assert_eq!(with_legacy[0], primary);
        // One argv per legacy mountpoint (the slug-only path, plus the v1 digest
        // path when it differs from the current mountpoint), in order.
        assert_eq!(with_legacy.len(), 1 + legacy_paths.len());
        for (argv, path) in with_legacy[1..].iter().zip(&legacy_paths) {
            assert_eq!(*argv, SshPlacement::sshfs_unmount_argv(path));
        }
    }

    #[test]
    fn sshfs_unmount_plan_includes_v1_for_nondefault_placement() {
        let mut placement = match ssh() {
            Placement::Ssh(placement) => placement,
            _ => unreachable!(),
        };
        placement.port = 2222;
        let s = spec(DataMode::Sshfs, Placement::Ssh(placement));
        let legacy_paths = s.legacy_mountpoints();
        let plan = sshfs_unmount_plan(&s, &legacy_paths);
        let v1_mountpoint = &legacy_paths[1];
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0], SshPlacement::sshfs_unmount_argv(&s.mountpoint));
        assert_eq!(plan[2], SshPlacement::sshfs_unmount_argv(v1_mountpoint));
    }

    #[test]
    fn sshfs_unmount_plan_omits_unavailable_legacy_path() {
        let s = spec(DataMode::Sshfs, Placement::Local);
        assert_eq!(
            sshfs_unmount_plan(&s, &[]),
            vec![SshPlacement::sshfs_unmount_argv(&s.mountpoint)]
        );
    }

    #[test]
    fn legacy_unmount_success_warns_when_primary_unmount_fails() {
        let s = spec(DataMode::Sshfs, ssh());
        let captured = CapturedWarnings::default();
        let result = tracing::subscriber::with_default(captured.clone(), || {
            finish_sshfs_unmount(
                &s,
                Err(anyhow::anyhow!("primary mount is busy")),
                true,
                false,
            )
        });

        assert!(result.is_ok());
        let records = captured.records();
        assert_eq!(records.len(), 1);
        assert!(
            records[0]
                .get("error")
                .is_some_and(|value| value.contains("busy"))
        );
        assert_eq!(records[0].get("mountpoint"), Some(&s.mountpoint));
    }

    #[test]
    fn v1_legacy_unmount_success_does_not_mask_primary_failure() {
        let mut placement = match ssh() {
            Placement::Ssh(placement) => placement,
            _ => unreachable!(),
        };
        placement.port = 2222;
        let s = spec(DataMode::Sshfs, Placement::Ssh(placement));
        let v1_mountpoint = s.legacy_mountpoints()[1].clone();
        assert!(s.legacy_mountpoints().contains(&v1_mountpoint));
        let result = finish_sshfs_unmount(
            &s,
            Err(anyhow::anyhow!("primary mount is busy")),
            false,
            true,
        );

        assert!(result.is_err());
    }

    #[test]
    fn reaper_unmounts_and_removes_legacy_dirs_only() {
        let mounts = thegn_core::testenv::symlinked_tempdir();
        let mounts_path = mounts.real_path();
        let legacy = mounts_path.join("dev-box-srv-work");
        let current = mounts_path.join("dev-box-srv-work--0123456789abcdef0123456789abcdef");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::create_dir(&current).unwrap();
        let mut calls = Vec::new();
        let reaped = reap_legacy_mounts_with(mounts.path(), None, |argv| {
            calls.push(argv.to_vec());
            Ok(())
        });
        assert_eq!(reaped, 1);
        assert_eq!(
            calls,
            vec![SshPlacement::sshfs_unmount_argv(legacy.to_str().unwrap())]
        );
        assert!(!legacy.exists());
        assert!(current.exists());
    }

    #[test]
    fn reaper_does_not_follow_legacy_named_symlink() {
        let mounts = tempfile::tempdir().unwrap();
        let target = mounts
            .path()
            .join("target--0123456789abcdef0123456789abcdef");
        let link = mounts.path().join("legacy-name");
        std::fs::create_dir(&target).unwrap();
        if let Err(error) = thegn_core::fsperm::create_symlink(&target, &link, true) {
            if cfg!(unix) {
                panic!("symlink fixture: {error}");
            }
            return;
        }
        let mut calls = Vec::new();
        let reaped = reap_legacy_mounts_with(mounts.path(), None, |argv| {
            calls.push(argv.to_vec());
            Ok(())
        });
        assert_eq!(reaped, 0);
        assert!(calls.is_empty());
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(target.is_dir());
    }

    #[test]
    fn reaper_removes_known_unmounted_empty_legacy_directory_without_unmount() {
        let mounts = tempfile::tempdir().unwrap();
        let legacy = mounts.path().join("dev-box-srv-work");
        std::fs::create_dir(&legacy).unwrap();
        let mut calls = Vec::new();

        let reaped = reap_legacy_mounts_with(
            mounts.path(),
            Some(&std::collections::BTreeSet::new()),
            |argv| {
                calls.push(argv.to_vec());
                Ok(())
            },
        );

        assert_eq!(reaped, 1);
        assert!(calls.is_empty());
        assert!(!legacy.exists());
    }

    #[test]
    fn reaper_leaves_known_unmounted_nonempty_legacy_directory_alone() {
        let mounts = tempfile::tempdir().unwrap();
        let legacy = mounts.path().join("dev-box-srv-work");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("working-copy-file"), "data").unwrap();
        let mut calls = Vec::new();

        let reaped = reap_legacy_mounts_with(
            mounts.path(),
            Some(&std::collections::BTreeSet::new()),
            |argv| {
                calls.push(argv.to_vec());
                Ok(())
            },
        );

        assert_eq!(reaped, 0);
        assert!(calls.is_empty());
        assert!(legacy.join("working-copy-file").exists());
    }

    #[test]
    fn reaper_unmounts_a_mountinfo_legacy_path() {
        let mounts = thegn_core::testenv::symlinked_tempdir();
        let mounts_path = mounts.real_path();
        let legacy = mounts_path.join("dev-box-srv-work");
        std::fs::create_dir(&legacy).unwrap();
        let mounted = std::collections::BTreeSet::from([legacy.to_string_lossy().into_owned()]);
        let mut calls = Vec::new();

        let reaped = reap_legacy_mounts_with(mounts.path(), Some(&mounted), |argv| {
            calls.push(argv.to_vec());
            Ok(())
        });

        assert_eq!(reaped, 1);
        assert_eq!(
            calls,
            vec![SshPlacement::sshfs_unmount_argv(legacy.to_str().unwrap())]
        );
        assert!(!legacy.exists());
    }

    #[test]
    fn reaper_matches_mountinfo_path_through_symlinked_mounts_directory() {
        let mounts = thegn_core::testenv::symlinked_tempdir();
        let real_mounts = mounts.real_path();
        let legacy = real_mounts.join("dev-box-srv-work");
        std::fs::create_dir(&legacy).unwrap();
        let resolved_legacy = std::fs::canonicalize(&legacy).unwrap();
        let mounted =
            std::collections::BTreeSet::from([resolved_legacy.to_string_lossy().into_owned()]);
        let mut calls = Vec::new();

        let reaped = reap_legacy_mounts_with(mounts.path(), Some(&mounted), |argv| {
            calls.push(argv.to_vec());
            Ok(())
        });

        assert_eq!(reaped, 1);
        assert_eq!(
            calls,
            vec![SshPlacement::sshfs_unmount_argv(
                resolved_legacy.to_str().unwrap()
            )]
        );
        assert!(!legacy.exists());
    }

    #[test]
    fn bounded_unmount_runner_times_out_and_accepts_success() {
        let started = std::time::Instant::now();
        let timeout_result = run_unmount_with_timeout(
            &["sleep".into(), "5".into()],
            std::time::Duration::from_millis(200),
        );
        assert!(timeout_result.is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(3));

        assert!(
            run_unmount_with_timeout(&["true".into()], std::time::Duration::from_secs(2)).is_ok()
        );
    }

    #[test]
    fn staged_pull_never_deletes_into_the_working_copy() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let mut projection = spec(DataMode::Sync, ssh());
        projection.mountpoint = temp.path().join("mount").to_string_lossy().into_owned();
        let mut captured = Vec::new();

        mount_sync_with(&projection, |argv| {
            captured = argv.to_vec();
            Ok(())
        })
        .unwrap();

        assert!(captured.iter().any(|arg| arg == "--delete"));
        let destination = captured.last().unwrap();
        assert_ne!(destination, &local_dir(&projection.mountpoint));
        assert!(destination.ends_with('/'));
        let destination_path = std::path::Path::new(destination.trim_end_matches('/'));
        assert_eq!(
            destination_path.parent(),
            std::path::Path::new(&projection.mountpoint).parent()
        );
        assert!(
            destination_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("mount.thegn-stage-")
        );
    }

    #[test]
    fn staged_pull_failure_leaves_the_working_copy_untouched() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let mut projection = spec(DataMode::Sync, ssh());
        projection.mountpoint = temp.path().join("mount").to_string_lossy().into_owned();

        let result = mount_sync_with(&projection, |argv| {
            let destination = std::path::Path::new(argv.last().unwrap().trim_end_matches('/'));
            std::fs::write(destination.join("partial.txt"), b"partial").unwrap();
            Err(anyhow::anyhow!("simulated rsync failure"))
        });

        assert!(result.is_err());
        let working_copy = std::path::Path::new(&projection.mountpoint);
        assert_eq!(std::fs::read_dir(working_copy).unwrap().count(), 0);
        assert_eq!(
            std::fs::read_dir(working_copy.parent().unwrap())
                .unwrap()
                .count(),
            2
        );
    }

    #[test]
    fn staged_pull_swap_never_recursively_deletes_files_written_during_the_pull() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let mut projection = spec(DataMode::Sync, ssh());
        projection.mountpoint = temp.path().join("mount").to_string_lossy().into_owned();
        let working_copy = std::path::PathBuf::from(&projection.mountpoint);

        mount_sync_with(&projection, |argv| {
            // A concurrent launch saw the manifest, pulled in place and the
            // user edited inside the live working copy while this pull ran.
            std::fs::write(working_copy.join("unpushed-edit.txt"), b"keep me").unwrap();
            let destination = std::path::Path::new(argv.last().unwrap().trim_end_matches('/'));
            std::fs::write(destination.join("remote.txt"), b"remote").unwrap();
            Ok(())
        })
        .unwrap();

        assert_eq!(
            std::fs::read(working_copy.join("remote.txt")).unwrap(),
            b"remote"
        );
        let preserved = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("mount.thegn-old-")
            })
            .map(|old| std::fs::read(old.join("unpushed-edit.txt")).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(preserved, vec![b"keep me".to_vec()]);
    }

    #[test]
    fn staged_pull_swap_removes_the_untouched_empty_mountpoint() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let mut projection = spec(DataMode::Sync, ssh());
        projection.mountpoint = temp.path().join("mount").to_string_lossy().into_owned();

        mount_sync_with(&projection, |_| Ok(())).unwrap();

        assert!(std::fs::read_dir(temp.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".thegn-old-")
        }));
    }

    #[test]
    fn legacy_unmount_candidates_include_dead_fuse_roots() {
        let temp = tempfile::tempdir().unwrap();
        assert!(is_legacy_unmount_candidate(std::fs::symlink_metadata(
            temp.path()
        )));
        let file = temp.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(!is_legacy_unmount_candidate(std::fs::symlink_metadata(
            &file
        )));
        assert!(!is_legacy_unmount_candidate(std::fs::symlink_metadata(
            temp.path().join("absent")
        )));
        // `lstat` on a stale sshfs root (daemon gone) fails with ENOTCONN.
        assert!(is_legacy_unmount_candidate(Err(std::io::Error::from(
            std::io::ErrorKind::NotConnected
        ))));
    }

    #[test]
    fn claimed_sync_working_copy_refuses_re_pull_without_touching_local_tree() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let mut projection = spec(DataMode::Sync, ssh());
        projection.mountpoint = temp.path().join("mount").to_string_lossy().into_owned();

        mount_sync_with(&projection, |argv| {
            let destination = std::path::Path::new(argv.last().unwrap().trim_end_matches('/'));
            std::fs::write(destination.join("keep.txt"), b"keep").unwrap();
            Ok(())
        })
        .unwrap();
        let mountpoint = std::path::Path::new(&projection.mountpoint);
        let before = thegn_core::util::file_identity(mountpoint).unwrap();
        let pull_called = std::cell::Cell::new(false);
        let error = mount_sync_with(&projection, |_| {
            pull_called.set(true);
            Ok(())
        })
        .unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains("refusing to re-pull"), "{message}");
        assert!(message.contains("keep.txt"), "{message}");
        assert!(!pull_called.get());
        assert_eq!(thegn_core::util::file_identity(mountpoint).unwrap(), before);
        assert_eq!(std::fs::read(mountpoint.join("keep.txt")).unwrap(), b"keep");
        assert!(manifest::verify(&projection).is_ok());
    }

    #[test]
    fn deleted_remote_file_is_not_resurrected_by_an_unchanged_local_cache() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let remote = temp.path().join("remote");
        std::fs::create_dir(&remote).unwrap();
        std::fs::write(remote.join("old.txt"), b"old remote file").unwrap();
        let mut projection = spec(DataMode::Sync, ssh());
        projection.mountpoint = temp.path().join("mount").to_string_lossy().into_owned();
        let mountpoint = std::path::PathBuf::from(&projection.mountpoint);

        mount_sync_with(&projection, |argv| {
            let destination = std::path::Path::new(argv.last().unwrap().trim_end_matches('/'));
            std::fs::copy(remote.join("old.txt"), destination.join("old.txt")).unwrap();
            Ok(())
        })
        .unwrap();
        std::fs::remove_file(remote.join("old.txt")).unwrap();

        let pull_called = std::cell::Cell::new(false);
        let error = mount_sync_with(&projection, |_| {
            pull_called.set(true);
            Ok(())
        })
        .unwrap_err();

        assert!(format!("{error:#}").contains("old.txt"));
        assert!(!pull_called.get());
        assert!(!remote.join("old.txt").exists());
        assert_eq!(
            std::fs::read(mountpoint.join("old.txt")).unwrap(),
            b"old remote file"
        );
    }

    #[test]
    fn rsync_update_skipped_local_edit_is_reported_and_kept() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let mut projection = spec(DataMode::Sync, ssh());
        projection.mountpoint = temp.path().join("mount").to_string_lossy().into_owned();
        let mountpoint = std::path::PathBuf::from(&projection.mountpoint);

        mount_sync_with(&projection, |_| Ok(())).unwrap();
        // A remote-newer mtime can make `rsync --update` skip this different-size edit.
        std::fs::write(mountpoint.join("edited.txt"), b"larger local edit").unwrap();
        let pull_called = std::cell::Cell::new(false);
        let error = mount_sync_with(&projection, |_| {
            pull_called.set(true);
            Ok(())
        })
        .unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains("edited.txt"), "{message}");
        assert!(!pull_called.get());
        assert_eq!(
            std::fs::read(mountpoint.join("edited.txt")).unwrap(),
            b"larger local edit"
        );
    }

    #[test]
    fn claimed_empty_working_copy_refuses_transfer_before_a_concurrent_write_race() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let mut projection = spec(DataMode::Sync, ssh());
        projection.mountpoint = temp.path().join("mount").to_string_lossy().into_owned();
        let mountpoint = std::path::PathBuf::from(&projection.mountpoint);

        mount_sync_with(&projection, |_| Ok(())).unwrap();
        let pull_called = std::cell::Cell::new(false);
        let error = mount_sync_with(&projection, |_| {
            pull_called.set(true);
            std::fs::write(mountpoint.join("saved-during-repull.txt"), b"new save")?;
            Ok(())
        })
        .unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains("refusing to re-pull"), "{message}");
        assert!(
            message.contains("concurrent writes cannot be excluded"),
            "{message}"
        );
        assert!(!pull_called.get());
        assert!(!mountpoint.join("saved-during-repull.txt").exists());
    }

    #[test]
    fn bounded_transport_returns_by_deadline_when_a_descendant_holds_the_pipe() {
        let started = std::time::Instant::now();
        let result = run_bounded(
            &["sh".into(), "-c".into(), "sleep 30 & sleep 30".into()],
            std::time::Duration::from_millis(300),
        );

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn bounded_transport_error_keeps_stderr_and_exit_status() {
        let result = run_bounded(
            &["sh".into(), "-c".into(), "echo boom >&2; exit 3".into()],
            std::time::Duration::from_secs(5),
        );

        let error = result.unwrap_err().to_string();
        assert!(error.contains("boom"));
        assert!(error.contains("exited with"));
    }

    #[test]
    fn bounded_transport_reports_a_missing_binary() {
        let result = run_bounded(
            &["thegn-no-such-binary-xyz".into()],
            std::time::Duration::from_secs(2),
        );

        assert!(result.unwrap_err().to_string().contains("could not run"));
    }

    #[test]
    fn bounded_with_cancel_flag_returns_cancelled_quickly() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let setter = std::sync::Arc::clone(&flag);
        let handle = std::thread::Builder::new()
            .name("thegn-pcancel".into())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                setter.store(true, Ordering::Release);
            })
            .expect("spawn canceller");
        let started = std::time::Instant::now();
        let result = run_bounded_with(
            &["sleep".into(), "30".into()],
            std::time::Duration::from_secs(30),
            &flag,
        );
        handle.join().expect("canceller joins");
        let error = result.expect_err("cancelled run fails");
        let transport = error
            .downcast_ref::<TransportError>()
            .expect("typed transport error");
        assert!(matches!(transport.error, thegn_proc::ProcError::Cancelled));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn bounded_with_cancel_leaves_no_descendant() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("descendant.pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let setter = std::sync::Arc::clone(&flag);
        let watch = pid_file.clone();
        let handle = std::thread::Builder::new()
            .name("thegn-pcancel".into())
            .spawn(move || {
                for _ in 0..200 {
                    if watch.exists() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
                setter.store(true, Ordering::Release);
            })
            .expect("spawn canceller");
        let result = run_bounded_with(
            &["sh".into(), "-c".into(), script],
            std::time::Duration::from_secs(30),
            &flag,
        );
        handle.join().expect("canceller joins");
        assert!(result.is_err());
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("pid recorded")
            .trim()
            .parse()
            .expect("numeric pid");
        let mut gone = false;
        for _ in 0..100 {
            if transport_error_descendant_gone_or_zombie(pid) {
                gone = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(gone, "a cancelled run must not leave its descendant");
    }

    #[test]
    fn bounded_with_unset_flag_still_times_out() {
        let never = std::sync::atomic::AtomicBool::new(false);
        let result = run_bounded_with(
            &["sleep".into(), "30".into()],
            std::time::Duration::from_millis(300),
            &never,
        );
        assert!(result.unwrap_err().to_string().contains("timed out"));
    }

    #[test]
    fn mount_with_cancel_flag_kills_rolls_back_and_reports_cancelled() {
        let flag = std::sync::atomic::AtomicBool::new(true);
        let rolled = std::cell::Cell::new(false);
        let result = run_mount_bounded_with(
            &["sleep".into(), "30".into()],
            std::time::Duration::from_secs(30),
            &flag,
            || {
                rolled.set(true);
                Ok(())
            },
        );
        let error = result.expect_err("cancelled mount fails");
        assert!(matches!(
            error.downcast_ref::<TransportError>().map(|e| &e.error),
            Some(thegn_proc::ProcError::Cancelled)
        ));
        assert!(rolled.get());
    }

    #[test]
    fn bounded_transport_accepts_success() {
        assert!(run_bounded(&["true".into()], std::time::Duration::from_secs(2)).is_ok());
    }

    #[cfg(not(unix))]
    #[test]
    fn bounded_transport_refuses_without_process_tree_termination() {
        let error = run_bounded(
            &["thegn-no-such-binary-xyz".into()],
            std::time::Duration::from_secs(2),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("cannot bound the projection transport's process tree"));
        assert!(!error.contains("could not run"));
    }

    #[test]
    fn sshfs_mount_runner_times_out_reaps_and_rolls_back() {
        let rolled = std::cell::Cell::new(false);
        let started = std::time::Instant::now();
        let result = run_mount_bounded(
            &["sh".into(), "-c".into(), "sleep 30".into()],
            std::time::Duration::from_millis(300),
            || {
                rolled.set(true);
                Ok(())
            },
        );

        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert!(rolled.get());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn sshfs_mount_runner_rollback_failure_is_visible() {
        let result = run_mount_bounded(
            &["sh".into(), "-c".into(), "sleep 30".into()],
            std::time::Duration::from_millis(300),
            || Err(anyhow::anyhow!("fusermount boom")),
        );

        let error = result.unwrap_err().to_string();
        assert!(error.contains("timed out"));
        assert!(error.contains("fusermount boom"));
    }

    #[test]
    fn sshfs_mount_runner_omits_not_mounted_rollback_diagnostic() {
        let result = run_mount_bounded(
            &["sh".into(), "-c".into(), "sleep 30".into()],
            std::time::Duration::from_millis(300),
            || {
                Err(anyhow::anyhow!(
                    "fusermount3: entry for /mnt/test not found in /etc/mtab"
                ))
            },
        );

        let error = result.unwrap_err().to_string();
        assert!(error.contains("timed out"));
        assert!(!error.contains("rollback unmount also failed"));
    }

    #[test]
    fn sshfs_mount_runner_returns_when_the_leader_daemonizes() {
        let rolled = std::cell::Cell::new(false);
        let started = std::time::Instant::now();
        let result = run_mount_bounded(
            &["sh".into(), "-c".into(), "sleep 30 & exit 0".into()],
            std::time::Duration::from_secs(5),
            || {
                rolled.set(true);
                Ok(())
            },
        );

        assert!(result.is_ok());
        assert!(!rolled.get());
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    #[test]
    fn sshfs_mount_runner_reports_nonzero_exit_with_stderr_tail() {
        let rolled = std::cell::Cell::new(false);
        let result = run_mount_bounded(
            &["sh".into(), "-c".into(), "echo boom >&2; exit 3".into()],
            std::time::Duration::from_secs(5),
            || {
                rolled.set(true);
                Ok(())
            },
        );

        let error = result.unwrap_err().to_string();
        assert!(error.contains("boom"));
        assert!(error.contains("exited with"));
        assert!(!rolled.get());
    }

    #[test]
    fn sshfs_mount_runner_caps_the_stderr_tail() {
        let result = run_mount_bounded(
            &[
                "sh".into(),
                "-c".into(),
                "yes x | head -c 100000 >&2; echo END >&2; exit 1".into(),
            ],
            std::time::Duration::from_secs(5),
            || Ok(()),
        );

        let error = result.unwrap_err().to_string();
        assert!(error.contains("END"));
        assert!(error.len() < 4096 + 200);
    }

    #[test]
    fn sshfs_mount_runner_reports_a_missing_binary() {
        let rolled = std::cell::Cell::new(false);
        let result = run_mount_bounded(
            &["thegn-no-such-binary-xyz".into()],
            std::time::Duration::from_secs(2),
            || {
                rolled.set(true);
                Ok(())
            },
        );

        assert!(result.unwrap_err().to_string().contains("could not run"));
        assert!(!rolled.get());
    }

    // The shell runs its background child in the mount leader's process group
    // (sh -c has no job control), and the leader stays alive blocked in `wait`.
    // This test owns an isolated tempdir and has no shared lease/state; two
    // seconds is well above the time needed to fork and record the pid.
    #[test]
    fn sshfs_mount_runner_timeout_kills_the_whole_process_group() {
        if !std::path::Path::new("/proc/self/stat").exists() {
            return;
        }

        let dir = tempfile::tempdir().expect("create private descendant fixture directory");
        thegn_core::fsperm::restrict_dir_to_owner(dir.path())
            .expect("restrict descendant fixture directory");
        let pid_file = dir.path().join("descendant.pid");
        let result = run_mount_bounded(
            &[
                "sh".into(),
                "-c".into(),
                "sleep 30 & echo $! > \"$1\"; wait".into(),
                "sh".into(),
                pid_file.display().to_string(),
            ],
            std::time::Duration::from_secs(2),
            || Ok(()),
        );

        assert!(result.unwrap_err().to_string().contains("timed out"));
        let descendant_pid = std::fs::read_to_string(&pid_file)
            .expect("the leader records its descendant before the 2 s deadline")
            .trim()
            .parse::<u32>()
            .expect("the recorded descendant pid is numeric");
        let descendant_stat = std::path::PathBuf::from(format!("/proc/{descendant_pid}/stat"));
        let mut gone = false;
        for _ in 0..100 {
            match std::fs::read_to_string(&descendant_stat) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    gone = true;
                    break;
                }
                Ok(stat) => {
                    let state = stat
                        .rsplit_once(')')
                        .and_then(|(_, fields)| fields.split_whitespace().next());
                    if state == Some("Z") {
                        gone = true;
                        break;
                    }
                }
                Err(_) => {}
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            gone,
            "a timed-out mount must not leave its descendants running"
        );
    }

    // The shell exits successfully after starting the child, so try_wait reaps
    // the leader before the 5 s timeout; its group must remain untouched. This
    // test owns a separate tempdir and has no shared lease/state.
    #[test]
    fn sshfs_mount_runner_success_does_not_signal_the_daemonized_descendant() {
        if !std::path::Path::new("/proc/self/stat").exists() {
            return;
        }

        let dir = tempfile::tempdir().expect("create private descendant fixture directory");
        thegn_core::fsperm::restrict_dir_to_owner(dir.path())
            .expect("restrict descendant fixture directory");
        let pid_file = dir.path().join("descendant.pid");
        let result = run_mount_bounded(
            &[
                "sh".into(),
                "-c".into(),
                "sleep 30 & echo $! > \"$1\"; exit 0".into(),
                "sh".into(),
                pid_file.display().to_string(),
            ],
            std::time::Duration::from_secs(5),
            || Ok(()),
        );

        assert!(result.is_ok());
        let descendant_pid = std::fs::read_to_string(&pid_file)
            .expect("the leader records its daemonized descendant before exiting")
            .trim()
            .parse::<u32>()
            .expect("the recorded descendant pid is numeric");
        let descendant_stat = std::path::PathBuf::from(format!("/proc/{descendant_pid}/stat"));
        let stat = std::fs::read_to_string(descendant_stat)
            .expect("the successful mount daemon must keep running");
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().next());
        assert!(
            state.is_some_and(|state| state != "Z"),
            "a successful mount daemon must keep running"
        );
    }

    fn transport_error_descendant_gone_or_zombie(pid: u32) -> bool {
        let stat_path = std::path::PathBuf::from(format!("/proc/{pid}/stat"));
        match std::fs::read_to_string(stat_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Ok(stat) => stat
                .rsplit_once(')')
                .and_then(|(_, fields)| fields.split_whitespace().next())
                .is_some_and(|state| matches!(state, "Z" | "X" | "x")),
            Err(_) => false,
        }
    }

    #[test]
    fn transport_error_is_typed_for_spawn_nonzero_and_timeout() {
        let Err(spawn_error) = run_bounded(
            &["thegn-no-such-binary-xyz".into()],
            std::time::Duration::from_secs(2),
        ) else {
            panic!("a missing projection transport must fail");
        };
        assert!(matches!(
            spawn_error
                .downcast_ref::<TransportError>()
                .map(|error| &error.error),
            Some(thegn_proc::ProcError::Spawn {
                kind: std::io::ErrorKind::NotFound,
                ..
            })
        ));

        let Err(nonzero_error) = run_bounded(
            &["sh".into(), "-c".into(), "echo boom >&2; exit 3".into()],
            std::time::Duration::from_secs(5),
        ) else {
            panic!("a nonzero projection transport must fail");
        };
        let transport = nonzero_error
            .downcast_ref::<TransportError>()
            .expect("nonzero transport errors retain their type");
        let thegn_proc::ProcError::NonZero(status) = &transport.error else {
            panic!("exit 3 must be classified as nonzero");
        };
        assert_eq!(status.code(), Some(3));
        assert_eq!(transport.stderr_tail, "boom");
        assert_eq!(
            transport.to_string(),
            format!("sh failed: exited with {status}: boom")
        );

        let Err(timeout_error) = run_bounded(
            &["sleep".into(), "30".into()],
            std::time::Duration::from_millis(300),
        ) else {
            panic!("a timed-out projection transport must fail");
        };
        let transport = timeout_error
            .downcast_ref::<TransportError>()
            .expect("timeout errors retain their type");
        assert!(matches!(&transport.error, thegn_proc::ProcError::TimedOut));
        assert!(
            transport
                .to_string()
                .starts_with("sleep failed: timed out after 0.3s")
        );
    }

    #[test]
    fn transport_error_timed_out_unmount_is_never_not_mounted() {
        let Err(error) = run_unmount_with_timeout(
            &[
                "sh".into(),
                "-c".into(),
                "echo 'x: not mounted' >&2; sleep 30".into(),
            ],
            std::time::Duration::from_millis(500),
        ) else {
            panic!("a stalled unmount must fail");
        };
        assert!(matches!(
            error
                .downcast_ref::<TransportError>()
                .map(|error| &error.error),
            Some(thegn_proc::ProcError::TimedOut)
        ));
        assert!(!rollback_means_not_mounted(&error));
    }

    #[test]
    fn transport_error_nonzero_not_mounted_is_not_mounted() {
        let Err(error) = run_unmount_with_timeout(
            &[
                "sh".into(),
                "-c".into(),
                "echo 'fusermount: /x: not mounted' >&2; exit 1".into(),
            ],
            std::time::Duration::from_secs(2),
        ) else {
            panic!("a nonzero unmount must fail");
        };
        assert!(matches!(
            error
                .downcast_ref::<TransportError>()
                .map(|error| &error.error),
            Some(thegn_proc::ProcError::NonZero(_))
        ));
        assert!(rollback_means_not_mounted(&error));
    }

    #[test]
    fn transport_error_newline_split_not_mounted_is_not_not_mounted() {
        let sanitized = diagnostic_stderr_tail(b"operation not\nmounted files are busy\n");
        assert!(!not_mounted_text(&sanitized), "{sanitized:?}");
        if !crate::plugin::proc::bounded_group_termination_supported() {
            return;
        }
        let Err(error) = run_unmount_with_timeout(
            &[
                "sh".into(),
                "-c".into(),
                "printf 'operation not\\nmounted files are busy\\n' >&2; exit 1".into(),
            ],
            std::time::Duration::from_secs(2),
        ) else {
            panic!("a nonzero unmount must fail");
        };
        assert!(matches!(
            error
                .downcast_ref::<TransportError>()
                .map(|error| &error.error),
            Some(thegn_proc::ProcError::NonZero(_))
        ));
        assert!(!rollback_means_not_mounted(&error));
    }

    // Each shell leader stays blocked in `wait` after recording its direct
    // descendant, and both inherit the owned process group. The 2 s timeout
    // leaves time to write the pid file; each retry uses a separate private
    // directory and the runner must settle its group before returning.
    #[test]
    fn transport_error_repeated_timeouts_leave_no_descendants() {
        if !std::path::Path::new("/proc/self/stat").exists() {
            return;
        }

        for attempt in 0..3 {
            let dir = tempfile::tempdir().expect("create private transport fixture directory");
            thegn_core::fsperm::restrict_dir_to_owner(dir.path())
                .expect("restrict transport fixture directory");
            let pid_file = dir.path().join("descendant.pid");
            let Err(error) = run_bounded(
                &[
                    "sh".into(),
                    "-c".into(),
                    "sleep 30 & echo $! > \"$1\"; wait".into(),
                    "sh".into(),
                    pid_file.display().to_string(),
                ],
                std::time::Duration::from_secs(2),
            ) else {
                panic!("timed-out transport attempt {attempt} must fail");
            };
            assert!(matches!(
                error
                    .downcast_ref::<TransportError>()
                    .map(|error| &error.error),
                Some(thegn_proc::ProcError::TimedOut)
            ));
            let descendant_pid = std::fs::read_to_string(&pid_file)
                .expect("the shell records its descendant before timeout")
                .trim()
                .parse::<u32>()
                .expect("the recorded descendant pid is numeric");
            let mut gone = false;
            for _ in 0..100 {
                if transport_error_descendant_gone_or_zombie(descendant_pid) {
                    gone = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            assert!(gone, "timed-out retry {attempt} left a live descendant");
        }
    }

    #[test]
    fn transport_error_neutralizes_terminal_controls_in_stderr_tail() {
        let sanitized = diagnostic_stderr_tail("forged\u{1b}[31m\u{7}\u{202e}\n".as_bytes());
        assert!(sanitized.contains("forged"), "{sanitized:?}");
        assert!(
            !sanitized
                .chars()
                .any(|ch| ch.is_control() || thegn_core::pipeline_report::is_format_control(ch)),
            "{sanitized:?}"
        );
        if !crate::plugin::proc::bounded_group_termination_supported() {
            return;
        }
        let result = run_bounded(
            &[
                "sh".into(),
                "-c".into(),
                "printf '\\033[31mforged\\007\\n' >&2; exit 3".into(),
            ],
            std::time::Duration::from_secs(5),
        );
        let error = result.expect_err("nonzero stderr must fail");
        let transport = error
            .downcast_ref::<TransportError>()
            .expect("typed transport error");
        assert!(transport.stderr_tail.contains("forged"), "{transport:?}");
        assert!(
            !transport
                .stderr_tail
                .chars()
                .any(|ch| ch.is_control() || thegn_core::pipeline_report::is_format_control(ch)),
            "{:?}",
            transport.stderr_tail
        );
    }

    #[test]
    fn transport_host_validation_accepts_ipv6_and_rejects_option_words() {
        for host in [
            "dev-box",
            "user@dev-box",
            "me@[2001:db8::7]",
            "me@2001:db8::7",
            "[2001:db8::7]",
            "2001:db8::7",
        ] {
            assert!(validate_transport_host(host).is_ok(), "{host:?}");
        }
        for host in [
            "",
            "-oProxyCommand=id",
            "host\nname",
            "host name",
            "dev-box:/other",
            "dev-box:",
            "dev-box/other",
            "dev-box:22",
            "user@-oProxyCommand=id",
            "user@",
            "@dev-box",
            "a@b@c",
            "user@[2001:db8::7",
        ] {
            assert!(validate_transport_host(host).is_err(), "{host:?}");
        }
    }

    #[test]
    fn invalid_ssh_host_refuses_projection_before_creating_mountpoint() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let mut placement = match ssh() {
            Placement::Ssh(placement) => placement,
            _ => unreachable!(),
        };
        for invalid_host in [
            "-oProxyCommand=noop",
            "dev-box:/other",
            "dev-box:",
            "user@-oProxyCommand=id",
        ] {
            placement.host = invalid_host.into();
            for mode in [DataMode::Sshfs, DataMode::Sync] {
                let mut projection = spec(mode, Placement::Ssh(placement.clone()));
                projection.mountpoint = temp
                    .path()
                    .join(format!("mount-{mode:?}"))
                    .to_string_lossy()
                    .into_owned();
                let error = for_data_mode(&projection).mount(&projection).unwrap_err();
                assert!(error.to_string().contains("host"), "{error}");
                assert!(
                    !std::path::Path::new(&projection.mountpoint).exists(),
                    "{mode:?} created a mountpoint"
                );
                assert!(!manifest::manifest_path(&projection).exists());
            }
        }
    }

    #[test]
    fn sync_push_refuses_symlinked_working_copy_before_transport() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let mut projection = spec(DataMode::Sync, ssh());
        projection.mountpoint = temp.path().join("mount").to_string_lossy().into_owned();
        manifest::claim_or_verify(&projection).unwrap();
        let mountpoint = std::path::PathBuf::from(&projection.mountpoint);
        std::fs::remove_dir(&mountpoint).unwrap();
        let target = temp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("secret"), b"do not push").unwrap();
        if thegn_core::fsperm::create_symlink(&target, &mountpoint, true).is_err() {
            return;
        }

        let ran = std::cell::Cell::new(false);
        let result = push_sync_with(&projection, |_| {
            ran.set(true);
            Ok(())
        });
        assert!(result.is_err());
        assert!(!ran.get(), "rsync ran against a symlinked working copy");
        let message = result.unwrap_err().to_string();
        assert!(message.contains("not a real directory"), "{message}");
    }

    #[test]
    fn sync_push_accepts_owned_real_working_copy() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let mut projection = spec(DataMode::Sync, ssh());
        projection.mountpoint = temp.path().join("mount").to_string_lossy().into_owned();
        manifest::claim_or_verify(&projection).unwrap();

        let ran = std::cell::Cell::new(false);
        push_sync_with(&projection, |argv| {
            ran.set(true);
            assert!(!argv.is_empty());
            Ok(())
        })
        .unwrap();
        assert!(ran.get());
    }

    #[test]
    fn sync_push_refuses_invalid_destination_before_transport() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        for (index, invalid_host) in ["dev-box:/other", "dev-box:", "user@-oProxyCommand=id"]
            .into_iter()
            .enumerate()
        {
            let mut projection = spec(DataMode::Sync, ssh());
            projection.mountpoint = temp
                .path()
                .join(format!("mount-{index}"))
                .to_string_lossy()
                .into_owned();
            manifest::claim_or_verify(&projection).unwrap();
            if let Placement::Ssh(placement) = &mut projection.placement {
                placement.host = invalid_host.into();
            }
            let ran = std::cell::Cell::new(false);
            let result = push_sync_with(&projection, |_| {
                ran.set(true);
                Ok(())
            });
            assert!(result.is_err(), "{invalid_host:?}");
            assert!(!ran.get(), "{invalid_host:?}");
            let message = result.unwrap_err().to_string();
            assert!(message.contains("host"), "{message}");
        }
    }

    #[test]
    fn projection_path_diagnostics_escape_controls_and_stay_bounded() {
        let hostile = [
            "bad\u{1b}[31mname".to_string(),
            "bidi\u{202e}name".to_string(),
        ];
        let rendered = format_projection_paths(&hostile);
        assert!(rendered.contains("bad"), "{rendered:?}");
        assert!(
            !rendered
                .chars()
                .any(|ch| ch.is_control() || thegn_core::pipeline_report::is_format_control(ch)),
            "{rendered:?}"
        );

        let many: [String; 1_000] = std::array::from_fn(|index| format!("path-{index}"));
        let rendered = format_projection_paths(&many);
        assert!(
            rendered.chars().count() <= MAX_PROJECTION_LISTED_CHARS + 5,
            "{}",
            rendered.chars().count()
        );
        assert!(rendered.ends_with("..."), "{rendered:?}");

        let long = ["x".repeat(MAX_PROJECTION_LISTED_CHARS + 100)];
        let rendered = format_projection_paths(&long);
        assert!(
            rendered.chars().count() <= MAX_PROJECTION_LISTED_CHARS + 5,
            "{}",
            rendered.chars().count()
        );
        assert!(rendered.ends_with("..."), "{rendered:?}");
    }

    #[test]
    fn projection_paths_bounds_large_working_copy() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        for index in 0..(MAX_PROJECTION_WALK_PATHS + 10) {
            std::fs::write(temp.path().join(format!("file-{index:03}")), b"x").unwrap();
        }

        let paths = projection_paths(temp.path()).unwrap();
        assert_eq!(paths.len(), MAX_PROJECTION_WALK_PATHS);
    }

    #[cfg(unix)]
    #[test]
    fn projection_paths_inspection_error_escapes_controls() {
        use std::os::unix::fs::PermissionsExt;
        if crate::ipc::effective_uid() == Some(0) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let hostile = temp.path().join("bad\u{1b}[31m\u{202e}locked");
        std::fs::create_dir(&hostile).unwrap();
        std::fs::set_permissions(&hostile, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = projection_paths(temp.path());
        std::fs::set_permissions(&hostile, std::fs::Permissions::from_mode(0o700)).unwrap();
        let rendered = result.unwrap_err().to_string();
        assert!(rendered.contains("bad"), "{rendered:?}");
        assert!(
            !rendered
                .chars()
                .any(|ch| ch.is_control() || thegn_core::pipeline_report::is_format_control(ch)),
            "{rendered:?}"
        );
    }
}
