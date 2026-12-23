//! SSH-backed exec + file transport for VPS providers — the shim that satisfies
//! the provisioning pipeline's `caps().files` gate (a stock VPS has no
//! provider fs/exec API; sshd is the only channel).
//!
//! Design constraints, inherited from earlier incidents:
//! - **Secrets stay off every command line** (host and remote `ps`): the remote
//!   command is a bare `/bin/sh -s` and the actual script — env exports
//!   included — streams over **stdin**.
//! - **One connection for the whole pipeline when custody is valid**:
//!   `ControlMaster=auto` + `ControlPersist` let the pipeline's dozens of small
//!   execs share a single TCP/auth handshake. A refused socket directory or an
//!   overlong socket path disables multiplexing for that connection.
//! - **Timeout-cancellable**: `tokio::process` with `kill_on_drop`, so the
//!   caller's `tokio::time::timeout` around `run_exec` actually kills a hung
//!   ssh instead of leaking it (the provision watchdog contract).
//! - **Fresh-host-key churn**: `StrictHostKeyChecking=accept-new` against a
//!   per-instance known_hosts file ([`super::registry::known_hosts_path`]),
//!   deleted with the instance.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;

use anyhow::{Context, Result, anyhow};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use super::registry;

/// Retained output of a one-shot exec (the last 1 MiB of stdout and of stderr);
/// same value as machine0's `REBUILD_OUTPUT_CAP` and the host hook capture cap.
pub const EXEC_OUTPUT_CAP: usize = 1024 * 1024;

/// A resolved ssh endpoint for one instance.
#[derive(Debug, Clone)]
pub struct SshShim {
    pub name: String,
    pub ip: String,
    pub user: String,
    pub key_path: PathBuf,
    /// Full provider identity used to isolate the known-hosts pin when known.
    pub scope: Option<registry::ScopedKey>,
}

/// A remote command result whose output retains only the tail of each stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CappedExec {
    pub code: i32,
    pub output: String,
    pub dropped: u64,
}

/// Render capped one-shot output, marking how many earlier bytes were dropped.
/// Output that fits the cap remains byte-for-byte unchanged after lossy decoding.
pub fn render_capped_output(output: &[u8], dropped: u64) -> String {
    if dropped == 0 {
        String::from_utf8_lossy(output).into_owned()
    } else {
        format!(
            "[thegn: {dropped} earlier output bytes dropped]\n{}",
            String::from_utf8_lossy(output)
        )
    }
}

async fn read_tail_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
) -> io::Result<(Vec<u8>, u64)> {
    const CHUNK_BYTES: usize = 8192;
    let mut chunk = [0_u8; CHUNK_BYTES];
    let mut tail = VecDeque::with_capacity(cap);
    let mut dropped = 0_u64;
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        if cap == 0 {
            dropped = dropped.saturating_add(read as u64);
        } else if read >= cap {
            dropped = dropped.saturating_add(tail.len() as u64);
            dropped = dropped.saturating_add((read - cap) as u64);
            tail.clear();
            tail.extend(&chunk[read - cap..read]);
        } else {
            let excess = tail.len().saturating_add(read).saturating_sub(cap);
            tail.drain(..excess);
            dropped = dropped.saturating_add(excess as u64);
            tail.extend(&chunk[..read]);
        }
    }
    Ok((tail.make_contiguous().to_vec(), dropped))
}

/// Retained stderr of a bounded file read (for its error message only).
const READ_STDERR_CAP: usize = 64 * 1024;

/// Read `reader` to its end unless it holds more than `max` bytes: `Some(bytes)`
/// when it fits, `None` as soon as byte `max + 1` arrives (nothing past it is
/// read or buffered).
pub(crate) async fn read_head_limited<R: AsyncRead + Unpin>(
    reader: R,
    max: usize,
) -> io::Result<Option<Vec<u8>>> {
    let limit = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    reader.take(limit).read_to_end(&mut bytes).await?;
    Ok((bytes.len() <= max).then_some(bytes))
}

/// Exit status and the separate output streams of one stdin-fed script.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawOutput {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl RawOutput {
    /// Both streams, stdout first, for diagnostics.
    fn combined(&self) -> String {
        let mut bytes = self.stdout.clone();
        bytes.extend_from_slice(&self.stderr);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Spawn `argv` and stream `script` to its stdin, collecting stdout and stderr
/// separately (file reads return stdout alone; stderr is diagnostics only).
async fn run_script(argv: &[String], script: &str) -> Result<RawOutput> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| anyhow!("ssh: empty command"))?;
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh")?;
    let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("ssh stdin"))?;
    let payload = script.as_bytes().to_vec();
    // Feed stdin concurrently with output collection (a large script must
    // not deadlock against a filling stdout pipe).
    let feeder = tokio::spawn(async move {
        let _ = stdin.write_all(&payload).await; // best-effort: ssh may have exited early; wait_with_output reports it
        let _ = stdin.shutdown().await; // best-effort: same
    });
    let out = child.wait_with_output().await.context("ssh wait")?;
    let _ = feeder.await; // best-effort: feeder has no panic path worth surfacing here
    Ok(RawOutput {
        code: out.status.code().unwrap_or(-1),
        stdout: out.stdout,
        stderr: out.stderr,
    })
}

/// A remote `cat`'s result as file bytes: stdout only, so a warning on stderr
/// can never be appended to the file contents. A failure names the remote
/// reason (stderr) so a missing file and a refused connection are told apart.
fn read_result(path: &str, raw: RawOutput) -> Result<Vec<u8>> {
    if raw.code == 0 {
        Ok(raw.stdout)
    } else {
        Err(read_failure(path, raw.code, &raw.stderr))
    }
}

fn read_failure(path: &str, code: i32, stderr: &[u8]) -> anyhow::Error {
    let reason = String::from_utf8_lossy(stderr);
    let reason = reason.trim();
    if reason.is_empty() {
        anyhow!("read {path}: exit {code}")
    } else {
        anyhow!("read {path}: exit {code}: {reason}")
    }
}

/// Normalize a nonempty relative path so a remote command sees a literal
/// operand: prefixed with `./`, a name starting with `-`, `(`, or `!` cannot
/// be parsed as an option or a GNU `find` expression token (`find` has no
/// `--` for its starting points). Absolute and empty paths are unchanged.
fn literal_path(path: &str) -> String {
    if !path.is_empty() && !path.starts_with('/') {
        format!("./{path}")
    } else {
        path.to_string()
    }
}

/// `path` as a shell word that a command can never take for an option or
/// `find` expression token.
fn path_operand(path: &str) -> String {
    thegn_core::util::sh_quote(&literal_path(path))
}

/// Normalize a provider-exec argv into one shell script. The provisioning
/// pipeline always sends `["/bin/sh", "-lc", script]`; anything else is
/// quote-joined verbatim. Only a program named exactly `sh` is unwrapped: the
/// script then runs under the remote `/bin/sh -s`, so unwrapping `bash -c`
/// (or `zsh`, `fish`, `ssh`, ...) would run it under the wrong interpreter.
/// Pure (unit-tested).
pub fn script_from_argv(argv: &[String]) -> String {
    match argv {
        [sh, flag, script]
            if (sh == "sh" || sh.ends_with("/sh")) && (flag == "-lc" || flag == "-c") =>
        {
            script.clone()
        }
        _ => argv
            .iter()
            .map(|a| thegn_core::util::sh_quote(a))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// The full stdin-streamed script: env exports + optional `cd` + the body.
/// Exports (not `env` prefixes) so secrets ride stdin, never an argv. A missing
/// cwd exits with the shared status and never runs the body elsewhere. Pure.
pub fn stdin_script(script: &str, cwd: Option<&str>, env: &[(String, String)]) -> Result<String> {
    let mut out = String::new();
    for (k, v) in env {
        // Keys are caller-controlled config (env_passthrough names); values are
        // quoted so arbitrary secret bytes survive.
        if k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !k.is_empty() {
            writeln!(out, "export {k}={}", thegn_core::util::sh_quote(v))
                .expect("writing to String cannot fail");
        }
    }
    let cwd = cwd.map(str::trim).filter(|d| !d.is_empty());
    if let Some(d) = cwd
        && (!d.starts_with('/') || d.chars().any(|c| matches!(c, '\0' | '\r' | '\n')))
    {
        return Err(anyhow!(
            "ssh exec: cwd must be an absolute path without control characters"
        ));
    }
    if let Some(d) = cwd {
        writeln!(
            out,
            "cd -- {} || {{ printf '%s\\n' 'thegn: remote working directory is missing or not accessible' >&2; exit {}; }}",
            thegn_core::util::sh_quote(d),
            crate::provider::EXEC_CWD_FAILED_STATUS
        )
        .expect("writing to String cannot fail");
    }
    out.push_str(script);
    out.push('\n');
    Ok(out)
}

impl SshShim {
    /// Ensure OpenSSH can persist this instance's first-contact host key.
    pub fn prepare_known_hosts(&self) -> Result<()> {
        registry::checked_name(&self.name)?;
        registry::ensure_known_hosts_dir()
            .context("vps ssh: cannot create the per-instance known_hosts directory")?;
        Ok(())
    }

    /// The shared ssh option set (control plane): batch, safe multiplexing,
    /// pinned per-instance host key, quiet. Pure over `self` (unit-tested).
    pub fn base_argv(&self) -> Result<Vec<String>> {
        let control = control_socket_path_for_scoped(&self.key_path, self.scope.as_ref());
        self.base_argv_with(control.as_deref())
    }

    fn base_argv_with(&self, control: Option<&std::path::Path>) -> Result<Vec<String>> {
        let kh = match &self.scope {
            Some(scope) => registry::scoped_known_hosts_path(scope)?,
            None => registry::known_hosts_path(&self.name)?,
        };
        // The identity is part of the multiplexing namespace. This is
        // load-bearing for managed-key rotation: a connection made with the
        // old key must never satisfy the replacement-key connectivity proof by
        // reusing the old key's already-authenticated ControlMaster.
        let mut v: Vec<String> = vec![
            "ssh".into(),
            // Hermetic: a thegn-managed remote pins its own identity, known_hosts,
            // and options below — never read the user's personal ~/.ssh/config
            // (its Host rules don't apply to a direct-IP managed connection, and a
            // home-manager/nix-store config file is root-owned, which OpenSSH
            // rejects as "Bad owner or permissions", breaking every managed ssh).
            "-F".into(),
            "/dev/null".into(),
            "-o".into(),
            "BatchMode=yes".into(),
        ];
        // Host-key policy comes from the one chokepoint: a managed fresh instance
        // pins accept-new into its per-instance known_hosts (deleted with the
        // instance). See `thegn_core::hostkey` and the host-key ratchet.
        v.extend(thegn_core::hostkey::host_key_args(
            thegn_core::hostkey::HostKeyClass::ManagedFresh,
            &thegn_core::hostkey::HostKeyContext {
                known_hosts: Some(kh.display().to_string()),
                ..Default::default()
            },
        ));
        if let Some(control) = control {
            v.extend([
                "-o".into(),
                "ControlMaster=auto".into(),
                "-o".into(),
                format!("ControlPath={}", control.display()),
                "-o".into(),
                "ControlPersist=90".into(),
            ]);
        } else {
            v.extend([
                "-o".into(),
                "ControlMaster=no".into(),
                "-o".into(),
                "ControlPath=none".into(),
            ]);
        }
        v.extend([
            "-o".into(),
            "ConnectTimeout=10".into(),
            "-o".into(),
            "LogLevel=ERROR".into(),
            "-o".into(),
            "IdentitiesOnly=yes".into(),
            "-i".into(),
            self.key_path.to_string_lossy().into_owned(),
            format!("{}@{}", self.user, self.ip),
        ]);
        Ok(v)
    }

    /// Run `full_script` remotely by streaming it to `/bin/sh -s` on **stdin**
    /// — the single primitive under exec and file ops. The script rides stdin
    /// (never argv): ssh space-joins any remote-command argv and the remote shell
    /// re-splits it, so a multi-word `sh -c <script>` would mangle (e.g. `mkdir`
    /// loses its operand). File writes embed their payload *inside* the script as
    /// base64 (see [`write`](Self::write)), so there is never a second stdin
    /// channel to multiplex.
    async fn run_raw(&self, full_script: &str) -> Result<RawOutput> {
        self.prepare_known_hosts()?;
        let mut argv = self.base_argv()?;
        argv.push("--".into());
        argv.push("/bin/sh".into());
        argv.push("-s".into());
        run_script(&argv, full_script).await
    }

    /// One-shot exec: `(exit_code, combined output)` — the pipeline's
    /// `run_exec` shape. Secrets ride the stdin-streamed exports preamble. A
    /// missing cwd exits with the shared status and never runs the body elsewhere.
    pub async fn run_exec(
        &self,
        argv: &[String],
        cwd: Option<&str>,
        env: &[(String, String)],
    ) -> Result<(i32, String)> {
        let exec = self
            .run_exec_capped(argv, cwd, env, EXEC_OUTPUT_CAP)
            .await?;
        Ok((
            exec.code,
            render_capped_output(exec.output.as_bytes(), exec.dropped),
        ))
    }

    /// One-shot exec retaining only the last `cap` bytes of stdout and stderr.
    /// Each stream is capped independently; output is returned as stdout tail
    /// followed by stderr tail, with the combined number of discarded bytes.
    pub async fn run_exec_capped(
        &self,
        argv: &[String],
        cwd: Option<&str>,
        env: &[(String, String)],
        cap: usize,
    ) -> Result<CappedExec> {
        let script = stdin_script(&script_from_argv(argv), cwd, env)?;
        self.prepare_known_hosts()?;
        let mut ssh_argv = self.base_argv()?;
        ssh_argv.push("--".into());
        ssh_argv.push("/bin/sh".into());
        ssh_argv.push("-s".into());
        let mut child = tokio::process::Command::new(&ssh_argv[0])
            .args(&ssh_argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("spawn ssh")?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("ssh stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("ssh stdout"))?;
        let stderr = child.stderr.take().ok_or_else(|| anyhow!("ssh stderr"))?;
        let payload = script.into_bytes();
        let feeder = tokio::spawn(async move {
            let _ = stdin.write_all(&payload).await; // best-effort: ssh may have exited early
            let _ = stdin.shutdown().await; // best-effort: same
        });
        let (stdout_result, stderr_result, status_result) = tokio::join!(
            read_tail_capped(stdout, cap),
            read_tail_capped(stderr, cap),
            child.wait(),
        );
        match feeder.await {
            Ok(()) => {}
            Err(error) => tracing::debug!(%error, "ssh stdin feeder task failed"),
        }
        let (stdout, stdout_dropped) = stdout_result.context("read ssh stdout")?;
        let (stderr, stderr_dropped) = stderr_result.context("read ssh stderr")?;
        let status = status_result.context("ssh wait")?;
        let mut output = stdout;
        output.extend_from_slice(&stderr);
        Ok(CappedExec {
            code: status.code().unwrap_or(-1),
            output: String::from_utf8_lossy(&output).into_owned(),
            dropped: stdout_dropped.saturating_add(stderr_dropped),
        })
    }

    /// Read a remote file's bytes; `Err` when missing (the provision-marker
    /// contract: a missing marker must be an error, not empty bytes).
    pub async fn read(&self, path: &str) -> Result<Vec<u8>> {
        let p = path_operand(path);
        let raw = self.run_raw(&format!("cat -- {p}\n")).await?;
        read_result(path, raw)
    }

    /// Read a remote file's bytes, refusing one larger than `max` bytes. The
    /// file streams from `cat` and the read stops (killing ssh) as soon as it
    /// passes `max`, so a file that grows after it was sized cannot make the
    /// host buffer more than `max + 1` bytes.
    pub async fn read_limited(&self, path: &str, max: usize) -> Result<Vec<u8>> {
        let p = path_operand(path);
        self.prepare_known_hosts()?;
        let mut argv = self.base_argv()?;
        argv.push("--".into());
        argv.push("/bin/sh".into());
        argv.push("-s".into());
        let mut child = tokio::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("spawn ssh")?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("ssh stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("ssh stdout"))?;
        let stderr = child.stderr.take().ok_or_else(|| anyhow!("ssh stderr"))?;
        let payload = format!("cat -- {p}\n").into_bytes();
        let feeder = tokio::spawn(async move {
            let _ = stdin.write_all(&payload).await; // best-effort: ssh may have exited early
            let _ = stdin.shutdown().await; // best-effort: same
        });
        let stderr_reader = tokio::spawn(read_tail_capped(stderr, READ_STDERR_CAP));
        let head = read_head_limited(stdout, max).await;
        let over = !matches!(head, Ok(Some(_)));
        if over {
            // Past the limit (or a broken pipe): stop the transfer now rather
            // than waiting for the remote side to finish sending.
            let _ = child.start_kill(); // best-effort: it may already have exited
        }
        let status = child.wait().await.context("ssh wait")?;
        match feeder.await {
            Ok(()) => {}
            Err(error) => tracing::debug!(%error, "ssh stdin feeder task failed"),
        }
        let stderr = match stderr_reader.await {
            Ok(Ok((stderr, _dropped))) => stderr,
            Ok(Err(error)) => {
                tracing::debug!(%error, "ssh stderr read failed");
                Vec::new()
            }
            Err(error) => {
                tracing::debug!(%error, "ssh stderr reader task failed");
                Vec::new()
            }
        };
        let Some(bytes) = head.context("read ssh stdout")? else {
            anyhow::bail!("read {path}: the file exceeds the {max}-byte limit");
        };
        let code = status.code().unwrap_or(-1);
        if code == 0 {
            Ok(bytes)
        } else {
            Err(read_failure(path, code, &stderr))
        }
    }

    /// Write `data` to a remote path (parents created), with `mode`. The payload
    /// is base64-embedded *in the script* (decoded remotely with `base64 -d`), so
    /// it rides the single stdin channel to `sh -s` — binary-safe, and never on
    /// argv (which ssh would space-join + re-split).
    pub async fn write(&self, path: &str, data: &[u8], mode: &str) -> Result<()> {
        let script = write_script(path, data, mode);
        let raw = self.run_raw(&script).await?;
        if raw.code == 0 {
            Ok(())
        } else {
            Err(anyhow!(
                "write {path}: exit {}: {}",
                raw.code,
                raw.combined()
            ))
        }
    }

    /// List a remote directory (GNU `find`, one level).
    pub async fn list_dir(&self, path: &str) -> Result<Vec<crate::provider::FileEntry>> {
        let p = path_operand(path);
        let script = format!("find {p} -maxdepth 1 -mindepth 1 -printf '%y\\t%s\\t%f\\0'");
        let raw = self.run_raw(&format!("{script}\n")).await?;
        if raw.code != 0 {
            return Err(anyhow!("list {path}: exit {}", raw.code));
        }
        Ok(parse_find_listing(&String::from_utf8_lossy(&raw.stdout)))
    }

    /// Delete a remote path recursively (idempotent).
    pub async fn delete(&self, path: &str) -> Result<()> {
        let p = path_operand(path);
        let raw = self.run_raw(&format!("rm -rf -- {p}\n")).await?;
        if raw.code == 0 {
            Ok(())
        } else {
            Err(anyhow!(
                "delete {path}: exit {}: {}",
                raw.code,
                raw.combined()
            ))
        }
    }
}

fn write_script(path: &str, data: &[u8], mode: &str) -> String {
    use base64::Engine;

    let path = literal_path(path);
    let p = thegn_core::util::sh_quote(&path);
    let directory = std::path::Path::new(&path)
        .parent()
        .map(|d| d.to_string_lossy().into_owned())
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| ".".into());
    let dir = thegn_core::util::sh_quote(&directory);
    let template = thegn_core::util::sh_quote(&format!("{directory}/.thegn-write.XXXXXXXXXX"));
    let b64 = base64::engine::general_purpose::STANDARD.encode(data);
    format!(
        "mkdir -p {dir} && tmp=$(mktemp {template}) && {{ trap 'rm -f -- \"$tmp\"' EXIT; printf %s {b64} | base64 -d > \"$tmp\" && chmod {mode} \"$tmp\" && mv -fT -- \"$tmp\" {p}; }}"
    )
}

/// The ControlMaster multiplex socket template (`…/cm-%C`, `%C` = OpenSSH's
/// per-connection hash). A Unix-domain socket path is capped at ~104 bytes, so
/// the base dir MUST be short — a deep `$XDG_STATE_HOME` (e.g. under a profile
/// dir) blows the limit and every ssh fails with "path too long for Unix domain
/// socket". Prefer the short, private `$XDG_RUNTIME_DIR` (`/run/user/<uid>`),
/// then a per-user temp dir. If a nested `TMPDIR` makes that too long, use the
/// short per-user `/tmp/tg-ssh-<uid>-<digest>` fallback. The socket is ephemeral
/// (ControlPersist), so location is irrelevant beyond length + privacy. The
/// directory is checked for ownership, type and private permissions before
/// OpenSSH can use it.
pub fn control_socket_path() -> Option<PathBuf> {
    control_socket_path_for(PathBuf::from("managed").as_path())
}

/// Control socket template scoped to one SSH identity. OpenSSH's `%C` expands
/// from local-host/remote-host/port/user, but deliberately does not include the
/// identity file; without this suffix, key rotation could appear verified by
/// riding an old key's existing master connection.
pub fn control_socket_path_for(key_path: &std::path::Path) -> Option<PathBuf> {
    control_socket_path_for_on(thegn_core::sandbox_backend::host_os(), key_path)
}

fn control_socket_path_for_scoped(
    key_path: &std::path::Path,
    scope: Option<&registry::ScopedKey>,
) -> Option<PathBuf> {
    if scope.is_none() {
        return control_socket_path_for(key_path);
    }
    if thegn_core::sandbox_backend::host_os() == thegn_core::sandbox_backend::HostOs::Windows {
        return None;
    }
    let dir = control_dir_candidate(
        std::env::var_os("XDG_RUNTIME_DIR"),
        std::env::temp_dir(),
        std::env::var_os("HOME"),
        crate::ipc::effective_uid(),
        std::path::Path::new("/tmp"),
    );
    control_socket_path_in_scoped(&dir, key_path, scope)
}

/// [`control_socket_path_for`] with the host OS explicit: Win32-OpenSSH has no
/// ControlMaster, so Windows connects without multiplexing (and creates no
/// directory).
pub fn control_socket_path_for_on(
    os: thegn_core::sandbox_backend::HostOs,
    key_path: &std::path::Path,
) -> Option<PathBuf> {
    if os == thegn_core::sandbox_backend::HostOs::Windows {
        return None;
    }
    let dir = control_dir_candidate(
        std::env::var_os("XDG_RUNTIME_DIR"),
        std::env::temp_dir(),
        std::env::var_os("HOME"),
        crate::ipc::effective_uid(),
        std::path::Path::new("/tmp"),
    );
    control_socket_path_in(&dir, key_path)
}

fn control_identity(key_path: &std::path::Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"thegn/ssh-control-identity/v1\0");
    hasher.update(key_path.as_os_str().as_encoded_bytes());
    hasher.finalize()[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn control_dir_candidate(
    runtime_dir: Option<std::ffi::OsString>,
    temp_dir: PathBuf,
    home: Option<std::ffi::OsString>,
    uid: Option<u32>,
    short_base: &std::path::Path,
) -> PathBuf {
    if let Some(runtime_dir) = runtime_dir {
        let runtime_dir = PathBuf::from(runtime_dir);
        if runtime_dir.is_absolute() {
            let candidate = runtime_dir.join("tg-ssh");
            if control_dir_fits(&candidate) {
                return candidate;
            }
        }
    }
    let digest = control_home_digest(home);
    let temp_candidate = match &digest {
        Some(digest) => temp_dir.join(format!("tg-ssh-{}", &digest[..12])),
        None => temp_dir.join("tg-ssh-nohome"),
    };
    if control_dir_fits(&temp_candidate) {
        return temp_candidate;
    }
    match uid {
        Some(uid) => match digest {
            Some(digest) => short_base.join(format!("tg-ssh-{uid}-{}", &digest[..8])),
            None => short_base.join(format!("tg-ssh-{uid}-nohome")),
        },
        None => temp_candidate,
    }
}

fn control_home_digest(home: Option<std::ffi::OsString>) -> Option<String> {
    home.filter(|home| !home.is_empty()).map(|home| {
        let mut hasher = Sha256::new();
        hasher.update(b"thegn/ssh-control-home/v1\0");
        hasher.update(home.as_encoded_bytes());
        hasher.finalize()[..12]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    })
}

fn control_dir_fits(dir: &std::path::Path) -> bool {
    control_template(dir, std::path::Path::new("fit-probe")).is_some()
}

pub fn control_socket_path_in(
    dir: &std::path::Path,
    key_path: &std::path::Path,
) -> Option<PathBuf> {
    if let Err(error) = thegn_core::fsperm::ensure_private_dir(dir) {
        static WARN_ONCE: std::sync::Once = std::sync::Once::new();
        WARN_ONCE.call_once(|| {
            tracing::warn!(target: "thegn::ssh", dir = %dir.display(), error = %error, "ControlMaster directory refused; connecting without multiplexing");
        });
        return None;
    }
    let Some(template) = control_template(dir, key_path) else {
        static WARN_ONCE: std::sync::Once = std::sync::Once::new();
        WARN_ONCE.call_once(|| {
            tracing::warn!(target: "thegn::ssh", dir = %dir.display(), "ControlMaster socket path too long; connecting without multiplexing");
        });
        return None;
    };
    Some(template)
}

fn control_socket_path_in_scoped(
    dir: &std::path::Path,
    key_path: &std::path::Path,
    scope: Option<&registry::ScopedKey>,
) -> Option<PathBuf> {
    let Some(scope) = scope else {
        return control_socket_path_in(dir, key_path);
    };
    if let Err(error) = thegn_core::fsperm::ensure_private_dir(dir) {
        static WARN_ONCE: std::sync::Once = std::sync::Once::new();
        WARN_ONCE.call_once(|| {
            tracing::warn!(target: "thegn::ssh", dir = %dir.display(), error = %error, "ControlMaster directory refused; connecting without multiplexing");
        });
        return None;
    }
    control_template_scoped(dir, key_path, scope)
}

fn control_template(dir: &std::path::Path, key_path: &std::path::Path) -> Option<PathBuf> {
    let template = dir.join(format!("cm-{}-%C", control_identity(key_path)));
    if template.as_os_str().len() - 2 + 40 > 100 {
        return None;
    }
    Some(template)
}

fn control_template_scoped(
    dir: &std::path::Path,
    key_path: &std::path::Path,
    scope: &registry::ScopedKey,
) -> Option<PathBuf> {
    let mut hasher = Sha256::new();
    hasher.update(b"thegn/ssh-control-scoped-identity/v1\0");
    hasher.update(key_path.as_os_str().as_encoded_bytes());
    hasher.update(serde_json::to_vec(scope).ok()?);
    let digest = hasher.finalize()[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let template = dir.join(format!("cm-{digest}-%C"));
    (template.as_os_str().len() - 2 + 40 <= 100).then_some(template)
}

/// Parse NUL-delimited `find -printf '%y\t%s\t%f\0'` output into entries. Pure (unit-tested).
pub fn parse_find_listing(out: &str) -> Vec<crate::provider::FileEntry> {
    out.split('\0')
        .filter(|entry| !entry.is_empty())
        .filter_map(|l| {
            let mut it = l.splitn(3, '\t');
            let ty = it.next()?;
            let size = it.next()?.parse::<u64>().unwrap_or(0);
            let name = it.next()?.to_string();
            (!name.is_empty()).then_some(crate::provider::FileEntry {
                name,
                is_dir: ty == "d",
                size,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    struct FakeSsh {
        _dir: tempfile::TempDir,
        _state: thegn_core::testenv::IsolatedState,
    }

    #[cfg(unix)]
    fn fake_ssh() -> FakeSsh {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("ssh");
        std::fs::write(
            &executable,
            "#!/bin/sh\nscript=$(cat)\ncase \"$script\" in\n  cat\\ *) printf 'file-bytes'; printf 'read warning\\n' >&2 ;;\n  find\\ *) case \"$script\" in *\"-printf '%y\\\\t%s\\\\t%f\\\\0'\"*) printf 'f\\t3\\tfoo\\000'; printf 'f\\t99\\tfrom-stderr\\000' >&2 ;; *) exit 97 ;; esac ;;\n  *) exit 97 ;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let state = thegn_core::testenv::IsolatedState::with_env(&[("PATH", &path)]);
        FakeSsh {
            _dir: dir,
            _state: state,
        }
    }

    /// A fake `ssh` that admits only the fixture invocation and runs the
    /// streamed script with a real `/bin/sh -s` inside `workdir` (never the
    /// test's own cwd), with a deterministic C locale for diagnostics.
    #[cfg(unix)]
    fn local_exec_ssh(workdir: &std::path::Path) -> FakeSsh {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("ssh");
        let workdir = thegn_core::util::sh_quote(workdir.to_str().unwrap());
        std::fs::write(
            &executable,
            format!(
                "#!/bin/sh\ncase \" $* \" in\n  *\" root@192.0.2.1 -- /bin/sh -s \"*) ;;\n  *) printf 'unexpected ssh invocation\\n' >&2; exit 97 ;;\nesac\ncd {workdir} || exit 98\nexport LC_ALL=C\nexec /bin/sh -s\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let state = thegn_core::testenv::IsolatedState::with_env(&[("PATH", &path)]);
        FakeSsh {
            _dir: dir,
            _state: state,
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn file_ops_never_take_a_dash_leading_path_for_an_option() {
        let work = tempfile::tempdir().unwrap();
        std::fs::write(work.path().join("-n"), b"payload").unwrap();
        std::fs::write(work.path().join("-"), b"dashfile").unwrap();
        std::fs::create_dir(work.path().join("-sub")).unwrap();
        std::fs::write(work.path().join("-sub").join("inner"), b"abc").unwrap();
        std::fs::create_dir(work.path().join("(")).unwrap();
        std::fs::write(work.path().join("(").join("inside-paren"), b"p").unwrap();
        std::fs::create_dir(work.path().join("!")).unwrap();
        std::fs::write(work.path().join("!").join("inside-bang"), b"b").unwrap();
        std::fs::write(work.path().join("-victim"), b"x").unwrap();
        std::fs::write(work.path().join("sentinel"), b"keep").unwrap();
        let _fake_ssh = local_exec_ssh(work.path());
        let shim = fake_shim();

        // `cat -n` would number an empty stdin and "succeed" with no bytes.
        assert_eq!(shim.read("-n").await.unwrap(), b"payload");
        // `cat -- -` still reads stdin, not the file named `-`.
        assert_eq!(shim.read("-").await.unwrap(), b"dashfile");
        assert_eq!(shim.read_limited("-", 64).await.unwrap(), b"dashfile");
        assert_eq!(shim.read_limited("-n", 64).await.unwrap(), b"payload");
        // `find -sub ...` is an unknown predicate, not a starting point.
        assert_eq!(
            shim.list_dir("-sub").await.unwrap(),
            vec![crate::provider::FileEntry {
                name: "inner".into(),
                is_dir: false,
                size: 3,
            }]
        );
        // `find '('` and `find '!'` are expression tokens, not starting points.
        assert_eq!(
            shim.list_dir("(").await.unwrap(),
            vec![crate::provider::FileEntry {
                name: "inside-paren".into(),
                is_dir: false,
                size: 1,
            }]
        );
        assert_eq!(
            shim.list_dir("!").await.unwrap(),
            vec![crate::provider::FileEntry {
                name: "inside-bang".into(),
                is_dir: false,
                size: 1,
            }]
        );
        // `rm -rf -victim` is an invalid option and leaves the file behind.
        shim.delete("-victim").await.unwrap();
        assert!(!work.path().join("-victim").exists());
        // `mkdir -p -parent` and a dash-leading mktemp template would fail.
        shim.write("-parent/file", b"written", "600")
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(work.path().join("-parent").join("file")).unwrap(),
            b"written"
        );
        assert!(work.path().join("-n").exists());
        assert_eq!(
            std::fs::read(work.path().join("sentinel")).unwrap(),
            b"keep"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_reads_report_the_remote_reason() {
        let work = tempfile::tempdir().unwrap();
        let _fake_ssh = local_exec_ssh(work.path());
        let shim = fake_shim();

        let error = shim.read("absent-file").await.unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("absent-file: exit"), "{message}");
        assert!(message.contains("No such file"), "{message}");

        let error = shim.read_limited("absent-file", 64).await.unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("absent-file: exit"), "{message}");
        assert!(message.contains("No such file"), "{message}");
    }

    #[cfg(unix)]
    fn fake_shim() -> SshShim {
        SshShim {
            name: "fake-ssh-public-ops".into(),
            ip: "192.0.2.1".into(),
            user: "root".into(),
            key_path: "/tmp/fake-ssh-key".into(),
            scope: None,
        }
    }

    #[test]
    fn ssh_shim_windows_returns_none() {
        assert_eq!(
            control_socket_path_for_on(
                thegn_core::sandbox_backend::HostOs::Windows,
                std::path::Path::new("managed"),
            ),
            None
        );
    }

    #[tokio::test]
    async fn read_head_limited_stops_an_endless_stream_past_the_limit() {
        // A remote file that keeps growing (sandbox code appending to it) must
        // not be buffered past the limit: the read stops at byte `max + 1`.
        let endless = tokio::io::repeat(b'x');
        let head = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_head_limited(endless, 64 * 1024),
        )
        .await
        .expect("a bounded read must finish on an endless stream")
        .unwrap();
        assert_eq!(head, None);

        assert_eq!(
            read_head_limited(&b"0123"[..], 4).await.unwrap(),
            Some(b"0123".to_vec()),
            "a file of exactly the limit fits"
        );
        assert_eq!(read_head_limited(&b"01234"[..], 4).await.unwrap(), None);
        assert_eq!(
            read_head_limited(&b""[..], 0).await.unwrap(),
            Some(Vec::new())
        );
    }

    #[tokio::test]
    async fn read_tail_capped_keeps_the_last_bytes_and_counts_the_rest() {
        let (tail, dropped) = read_tail_capped(&b"0123456789"[..], 4).await.unwrap();
        assert_eq!(tail, b"6789");
        assert_eq!(dropped, 6);

        let (tail, dropped) = read_tail_capped(&b"0123456789"[..], 20).await.unwrap();
        assert_eq!(tail, b"0123456789");
        assert_eq!(dropped, 0);

        let (tail, dropped) = read_tail_capped(&b"0123456789"[..], 0).await.unwrap();
        assert!(tail.is_empty());
        assert_eq!(dropped, 10);

        let reader = (&b"012"[..]).chain(&b"345"[..]).chain(&b"6789"[..]);
        let (tail, dropped) = read_tail_capped(reader, 4).await.unwrap();
        assert_eq!(tail, b"6789");
        assert_eq!(dropped, 6);
    }

    #[test]
    fn render_capped_output_is_unchanged_under_the_cap() {
        assert_eq!(render_capped_output(b"abc", 0), "abc");
    }

    #[test]
    fn render_capped_output_marks_dropped_bytes() {
        let rendered = render_capped_output(b"tail", 7);
        assert!(rendered.starts_with("[thegn: 7 earlier output bytes dropped]\n"));
        assert!(rendered.ends_with("tail"));
    }

    #[test]
    fn prepare_known_hosts_refuses_an_invalid_name() {
        let shim = SshShim {
            name: "../x".into(),
            ip: "203.0.113.7".into(),
            user: "root".into(),
            key_path: "/state/ssh/key".into(),
            scope: None,
        };

        assert!(shim.prepare_known_hosts().is_err());
    }

    #[test]
    fn script_from_argv_unwraps_shell_invocations() {
        let argv = vec![
            "/bin/sh".to_string(),
            "-lc".to_string(),
            "echo hi".to_string(),
        ];
        assert_eq!(script_from_argv(&argv), "echo hi");
        let argv = vec!["sh".to_string(), "-c".to_string(), "true".to_string()];
        assert_eq!(script_from_argv(&argv), "true");
        // Anything else is quote-joined so spaces survive.
        let argv = vec!["git".to_string(), "log".to_string(), "a b".to_string()];
        assert_eq!(script_from_argv(&argv), "git log 'a b'");
    }

    #[test]
    fn script_from_argv_runs_non_sh_shells_under_their_own_interpreter() {
        for shell in [
            "bash",
            "/bin/bash",
            "zsh",
            "/usr/bin/fish",
            "ssh",
            "dash-ish",
        ] {
            let argv = vec![
                shell.to_string(),
                "-c".to_string(),
                "[[ -n x ]]".to_string(),
            ];
            assert_eq!(
                script_from_argv(&argv),
                format!("{} -c '[[ -n x ]]'", thegn_core::util::sh_quote(shell)),
                "{shell} must not be unwrapped into /bin/sh"
            );
        }
        let argv = vec![
            "/usr/bin/sh".to_string(),
            "-c".to_string(),
            "true".to_string(),
        ];
        assert_eq!(script_from_argv(&argv), "true");
    }

    #[test]
    fn read_returns_stdout_only_and_never_appends_stderr() {
        let raw = RawOutput {
            code: 0,
            stdout: b"{\"marker\":1}".to_vec(),
            stderr: b"bash: warning: setlocale: LC_ALL\n".to_vec(),
        };
        assert_eq!(read_result("/m", raw).unwrap(), b"{\"marker\":1}");
        let missing = RawOutput {
            code: 1,
            stdout: Vec::new(),
            stderr: b"cat: /m: No such file\n".to_vec(),
        };
        assert!(read_result("/m", missing).is_err());
    }

    #[tokio::test]
    async fn run_script_keeps_stdout_and_stderr_apart() {
        if !cfg!(unix) || !std::path::Path::new("/bin/sh").exists() {
            return;
        }
        let argv = vec!["/bin/sh".to_string(), "-s".to_string()];
        let raw = run_script(&argv, "printf FILE; printf WARN >&2; exit 0\n")
            .await
            .unwrap();
        assert_eq!(raw.code, 0);
        assert_eq!(raw.stdout, b"FILE");
        assert_eq!(raw.stderr, b"WARN");
        assert_eq!(read_result("/f", raw.clone()).unwrap(), b"FILE");
        assert_eq!(raw.combined(), "FILEWARN");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn public_read_returns_only_fake_ssh_stdout() {
        let _fake_ssh = fake_ssh();
        let bytes = fake_shim().read("/remote/file").await.unwrap();
        assert_eq!(bytes, b"file-bytes");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn public_list_dir_ignores_fake_ssh_stderr() {
        let _fake_ssh = fake_ssh();
        let entries = fake_shim().list_dir("/remote").await.unwrap();
        assert_eq!(
            entries,
            vec![crate::provider::FileEntry {
                name: "foo".into(),
                is_dir: false,
                size: 3,
            }]
        );
    }

    #[test]
    fn stdin_script_exports_env_and_cds_before_body() {
        let env = vec![
            ("GH_TOKEN".to_string(), "s3cr'et".to_string()),
            ("weird-key".to_string(), "dropped".to_string()),
        ];
        let s = stdin_script("echo hi", Some("/workspace"), &env).unwrap();
        // Secrets are quoted exports INSIDE the streamed script — never argv.
        assert!(s.contains("export GH_TOKEN="));
        assert!(s.contains("s3cr"));
        assert!(!s.contains("weird-key"), "non-identifier keys are dropped");
        let cd = s
            .find("cd ")
            .filter(|_| s.contains("/workspace"))
            .expect("cd present");
        let body = s.find("echo hi").expect("body present");
        assert!(cd < body, "cd precedes the body");
        // No cwd, no env ⇒ just the body.
        assert_eq!(stdin_script("true", None, &[]).unwrap(), "true\n");
    }

    #[test]
    fn stdin_script_cwd_failure_exits_before_body() {
        let s = stdin_script("echo BODY", Some("/work/a b"), &[]).unwrap();
        let cd = s.find("cd -- '/work/a b' ||").expect("checked cd present");
        let body = s.find("echo BODY").expect("body present");
        assert!(cd < body, "cd check precedes the body");
        assert!(s.contains(&format!(
            "exit {};",
            crate::provider::EXEC_CWD_FAILED_STATUS
        )));
        let cd_line = s.lines().find(|line| line.starts_with("cd ")).unwrap();
        assert!(!cd_line.contains("2>/dev/null"));
    }

    #[test]
    fn stdin_script_refuses_relative_or_control_cwd() {
        for cwd in [
            Some("relative"),
            Some("/a\nb"),
            Some("/a\0b"),
            Some("/a\rb"),
        ] {
            assert!(stdin_script("true", cwd, &[]).is_err(), "accepted {cwd:?}");
        }
        for cwd in [None, Some("  ")] {
            let script = stdin_script("true", cwd, &[]).unwrap();
            assert!(!script.contains("cd "));
        }
    }

    #[test]
    fn missing_cwd_never_runs_the_body() {
        use std::io::Write;

        if !cfg!(unix) || !std::path::Path::new("/bin/sh").exists() {
            return;
        }
        let temp = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut builder = tempfile::Builder::new();
                builder.permissions(std::fs::Permissions::from_mode(0o700));
                builder.tempdir().unwrap()
            }
            #[cfg(not(unix))]
            {
                tempfile::Builder::new().tempdir().unwrap()
            }
        };
        let missing = temp.path().join("missing");
        let script = stdin_script("echo RAN", Some(missing.to_str().unwrap()), &[]).unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(crate::provider::EXEC_CWD_FAILED_STATUS)
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains("RAN"));
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("thegn: remote working directory is missing or not accessible")
        );

        let existing = temp.path().canonicalize().unwrap();
        let script = stdin_script("pwd", Some(existing.to_str().unwrap()), &[]).unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            existing.to_str().unwrap()
        );
    }

    #[test]
    fn base_argv_pins_per_instance_known_hosts_and_multiplexes() {
        let shim = SshShim {
            name: "tg-dev-x1".into(),
            ip: "203.0.113.7".into(),
            user: "root".into(),
            key_path: "/state/ssh/sprite_ed25519".into(),
            scope: None,
        };
        let control = control_template(std::path::Path::new("/r/tg-ssh"), &shim.key_path).unwrap();
        let argv = shim.base_argv_with(Some(&control)).unwrap();
        assert_eq!(argv[0], "ssh");
        assert!(argv.contains(&"BatchMode=yes".to_string()));
        assert!(argv.contains(&"ControlMaster=auto".to_string()));
        assert!(argv.contains(&"IdentitiesOnly=yes".to_string()));
        // The host-key policy is the ManagedFresh chokepoint's, keyed by this
        // instance's per-instance known_hosts. Assert against ITS output rather
        // than a literal here (keeps host-key literals out of every file but
        // `hostkey.rs` — the ratchet).
        let kh = registry::known_hosts_path("tg-dev-x1").unwrap();
        let expected = thegn_core::hostkey::host_key_args(
            thegn_core::hostkey::HostKeyClass::ManagedFresh,
            &thegn_core::hostkey::HostKeyContext {
                known_hosts: Some(kh.display().to_string()),
                ..Default::default()
            },
        );
        for tok in &expected {
            assert!(argv.contains(tok), "missing host-key arg {tok}: {argv:?}");
        }
        assert!(
            expected.iter().any(|a| a.ends_with("tg-dev-x1")),
            "per-instance known_hosts pinned: {expected:?}"
        );
        assert_eq!(argv.last().unwrap(), "root@203.0.113.7");
    }

    #[test]
    fn scoped_provider_accounts_use_distinct_known_hosts_pins() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let first = registry::ScopedKey::new(
            "hetzner",
            "https://api.hetzner.cloud:443",
            "acct1-account-a",
            "controller-a",
            "same-name",
        )
        .unwrap();
        let second = registry::ScopedKey::new(
            "hetzner",
            "https://api.hetzner.cloud:443",
            "acct1-account-b",
            "controller-a",
            "same-name",
        )
        .unwrap();
        let first_pin = registry::scoped_known_hosts_path(&first).unwrap();
        let second_pin = registry::scoped_known_hosts_path(&second).unwrap();
        assert_ne!(first_pin, second_pin);

        let shim = SshShim {
            name: "same-name".into(),
            ip: "192.0.2.1".into(),
            user: "root".into(),
            key_path: "/state/account-a".into(),
            scope: Some(first),
        };
        let argv = shim.base_argv().unwrap();
        let expected = thegn_core::hostkey::host_key_args(
            thegn_core::hostkey::HostKeyClass::ManagedFresh,
            &thegn_core::hostkey::HostKeyContext {
                known_hosts: Some(first_pin.display().to_string()),
                ..Default::default()
            },
        );
        for token in expected {
            assert!(
                argv.contains(&token),
                "missing scoped host pin {token}: {argv:?}"
            );
        }
        let second_shim = SshShim {
            name: "same-name".into(),
            ip: "192.0.2.1".into(),
            user: "root".into(),
            key_path: "/state/account-a".into(),
            scope: Some(second),
        };
        assert_ne!(
            control_socket_path_for_scoped(&shim.key_path, shim.scope.as_ref()),
            control_socket_path_for_scoped(&second_shim.key_path, second_shim.scope.as_ref()),
        );
    }

    #[test]
    fn control_master_namespace_includes_the_identity_path() {
        let dir = std::path::Path::new("/r/tg-ssh");
        let old = control_template(dir, std::path::Path::new("/state/ssh/key")).unwrap();
        let replacement =
            control_template(dir, std::path::Path::new("/state/ssh/key.next-123")).unwrap();
        assert_ne!(old, replacement);
        assert_eq!(
            old,
            control_template(dir, std::path::Path::new("/state/ssh/key")).unwrap()
        );
        assert!(old.to_string_lossy().ends_with("-%C"));
    }

    #[cfg(unix)]
    #[test]
    fn control_identity_distinguishes_non_utf8_aliases() {
        use std::os::unix::ffi::OsStrExt;

        let first = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/k/\xff"));
        let second = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/k/\xfe"));
        assert_eq!(first.to_string_lossy(), second.to_string_lossy());
        assert_ne!(control_identity(first), control_identity(second));
    }

    #[cfg(unix)]
    #[test]
    fn refused_dir_disables_multiplexing() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let shim = SshShim {
            name: "tg-dev-x1".into(),
            ip: "203.0.113.7".into(),
            user: "root".into(),
            key_path: "/state/ssh/key".into(),
            scope: None,
        };

        assert!(
            control_socket_path_in(&link, &shim.key_path).is_none(),
            "a symlinked control directory must be refused"
        );
        let argv = shim.base_argv_with(None).unwrap();
        assert!(argv.contains(&"ControlMaster=no".to_string()));
        assert!(argv.contains(&"ControlPath=none".to_string()));
        assert!(!argv.contains(&"ControlMaster=auto".to_string()));
        assert!(!argv.contains(&"ControlPersist=90".to_string()));
        assert_eq!(argv.last().unwrap(), "root@203.0.113.7");
    }

    #[test]
    fn base_argv_refuses_an_invalid_name() {
        let shim = SshShim {
            name: "../x".into(),
            ip: "203.0.113.7".into(),
            user: "root".into(),
            key_path: "/state/ssh/key".into(),
            scope: None,
        };

        assert!(shim.base_argv_with(None).is_err());
        assert!(shim.base_argv().is_err());
    }

    #[test]
    fn control_dir_is_private_and_template_is_stable() {
        // A short base: sockets are capped near 100 bytes, and a nested TMPDIR
        // (nix-shell, nextest) can push the template past that cap.
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let dir = temp.path().join("sock");
        std::fs::create_dir(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let key = std::path::Path::new("/state/ssh/key");
        let first = control_template(std::path::Path::new("/r/tg-ssh"), key).unwrap();
        let second = control_template(std::path::Path::new("/r/tg-ssh"), key).unwrap();
        let other = control_template(
            std::path::Path::new("/r/tg-ssh"),
            std::path::Path::new("/state/ssh/other"),
        )
        .unwrap();
        assert_eq!(first, second);
        assert_ne!(first, other);
        assert!(first.to_string_lossy().ends_with("-%C"));
        assert!(control_socket_path_in(&dir, key).is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn overlong_socket_template_is_refused() {
        let dir = PathBuf::from("d".repeat(90));
        assert!(control_template(&dir, std::path::Path::new("/key")).is_none());
    }

    #[test]
    fn control_dir_candidate_prefers_an_absolute_runtime_dir() {
        let temp = PathBuf::from("/tmp/test-temp");
        let short_base = std::path::Path::new("/tmp");
        assert_eq!(
            control_dir_candidate(
                Some("/run/user/1000".into()),
                temp.clone(),
                None,
                None,
                short_base,
            ),
            PathBuf::from("/run/user/1000/tg-ssh")
        );
        let relative = control_dir_candidate(
            Some("relative".into()),
            temp.clone(),
            Some("/home/a".into()),
            None,
            short_base,
        );
        let second_home =
            control_dir_candidate(None, temp.clone(), Some("/home/b".into()), None, short_base);
        assert!(relative.starts_with(&temp));
        assert_ne!(relative, second_home);
        assert_eq!(
            control_dir_candidate(None, temp.clone(), None, None, short_base),
            temp.join("tg-ssh-nohome")
        );
        assert_eq!(
            control_dir_candidate(None, temp.clone(), Some("".into()), None, short_base),
            temp.join("tg-ssh-nohome")
        );
    }

    #[test]
    fn control_dir_candidate_uses_a_short_tmp_fallback_under_a_long_temp_dir() {
        let temp = PathBuf::from(format!("/tmp/{}", "n".repeat(80)));
        let candidate = control_dir_candidate(
            None,
            temp.clone(),
            Some("/home/a".into()),
            Some(1000),
            std::path::Path::new("/tmp"),
        );
        assert!(candidate.to_string_lossy().starts_with("/tmp/tg-ssh-1000-"));
        assert!(!candidate.starts_with(&temp));
        assert!(control_template(&candidate, std::path::Path::new("/state/ssh/key")).is_some());
    }

    #[test]
    fn control_dir_short_fallback_is_per_user_and_per_home() {
        let temp = PathBuf::from(format!("/tmp/{}", "n".repeat(80)));
        let short_base = std::path::Path::new("/tmp");
        let user_a_home_a = control_dir_candidate(
            None,
            temp.clone(),
            Some("/home/a".into()),
            Some(1000),
            short_base,
        );
        let user_b_home_a = control_dir_candidate(
            None,
            temp.clone(),
            Some("/home/a".into()),
            Some(1001),
            short_base,
        );
        let user_a_home_b = control_dir_candidate(
            None,
            temp.clone(),
            Some("/home/b".into()),
            Some(1000),
            short_base,
        );
        let user_b_home_b = control_dir_candidate(
            None,
            temp.clone(),
            Some("/home/b".into()),
            Some(1001),
            short_base,
        );
        assert_ne!(user_a_home_a, user_b_home_a);
        assert_ne!(user_a_home_a, user_a_home_b);
        assert_ne!(user_a_home_a, user_b_home_b);
        assert_ne!(user_b_home_a, user_a_home_b);
        assert_ne!(user_b_home_a, user_b_home_b);
        assert_ne!(user_a_home_b, user_b_home_b);
        assert_eq!(
            control_dir_candidate(None, temp, None, Some(1000), short_base),
            PathBuf::from("/tmp/tg-ssh-1000-nohome")
        );
    }

    #[test]
    fn control_dir_candidate_skips_an_overlong_runtime_dir() {
        let temp = PathBuf::from("/tmp/test-temp");
        let runtime = format!("/{}", "r".repeat(60));
        let fallback = control_dir_candidate(
            Some(runtime.into()),
            temp.clone(),
            Some("/home/a".into()),
            Some(1000),
            std::path::Path::new("/tmp"),
        );
        assert!(fallback.to_string_lossy().starts_with("/tmp/tg-ssh-1000-"));
        assert!(control_dir_fits(&fallback));

        let runtime_candidate = control_dir_candidate(
            Some("/run/user/1000".into()),
            temp,
            Some("/home/a".into()),
            Some(1000),
            std::path::Path::new("/tmp"),
        );
        assert_eq!(runtime_candidate, PathBuf::from("/run/user/1000/tg-ssh"));
    }

    #[test]
    fn control_dir_candidate_keeps_a_short_temp_dir() {
        // The candidate needs at most 31 bytes, including the digest suffix.
        let temp = PathBuf::from("/t");
        let home = Some("/home/a".into());
        let digest = control_home_digest(home.clone()).unwrap();
        let candidate = control_dir_candidate(
            None,
            temp.clone(),
            home,
            Some(1000),
            std::path::Path::new("/tmp"),
        );
        assert_eq!(candidate, temp.join(format!("tg-ssh-{}", &digest[..12])));
        assert!(control_dir_fits(&candidate));
    }

    #[test]
    fn control_dir_candidate_without_uid_keeps_the_temp_dir() {
        let temp = PathBuf::from(format!("/tmp/{}", "n".repeat(80)));
        let candidate = control_dir_candidate(
            None,
            temp.clone(),
            Some("/home/a".into()),
            None,
            std::path::Path::new("/tmp"),
        );
        assert!(candidate.starts_with(&temp));
        assert!(!control_dir_fits(&candidate));
    }

    #[test]
    fn find_listing_parses_types_sizes_names() {
        let out = "d\t4096\tsrc\0f\t120\tmain.rs\0l\t10\tlink\0bogus\0";
        let entries = parse_find_listing(out);
        assert_eq!(entries.len(), 3);
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].name, "src");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].size, 120);
        assert!(!entries[2].is_dir, "symlink is not a dir");
        assert!(parse_find_listing("").is_empty());
    }

    #[test]
    fn find_listing_keeps_newlines_inside_names() {
        let entries = parse_find_listing("f\t2\ta\nb\0f\t1\tlast\0");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a\nb");
        assert_eq!(entries[0].size, 2);
        assert_eq!(entries[1].name, "last");
    }

    #[test]
    fn write_script_decodes_and_chmods_a_same_directory_temporary_before_rename() {
        let script = write_script("/remote dir/script", b"echo safe", "700");
        assert!(
            script.contains("mktemp '/remote dir/.thegn-write.XXXXXXXXXX'"),
            "{script}"
        );
        assert!(script.contains("trap 'rm -f -- \"$tmp\"' EXIT"));
        assert!(script.contains("base64 -d > \"$tmp\" && chmod 700 \"$tmp\""));
        assert!(script.contains("&& mv -fT -- \"$tmp\" '/remote dir/script'"));
        assert!(!script.contains(" > '/remote dir/script'"));
    }

    #[cfg(unix)]
    #[test]
    fn write_script_replaces_the_target_after_decode_and_chmod() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("sub dir").join("script");
        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(write_script(
                target.to_str().unwrap(),
                b"echo safe\n",
                "700",
            ))
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read(&target).unwrap(), b"echo safe\n");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::read_dir(target.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_script_handles_a_long_destination_basename() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("n".repeat(240));
        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(write_script(
                target.to_str().unwrap(),
                b"long name\n",
                "600",
            ))
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read(&target).unwrap(), b"long name\n");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn write_script_fails_for_a_directory_destination_without_staging_inside_it() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(write_script(
                target.to_str().unwrap(),
                b"must not appear",
                "600",
            ))
            .status()
            .unwrap();
        assert!(!status.success());
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn failed_write_keeps_the_existing_target_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("script");
        std::fs::write(&target, b"previous script\n").unwrap();
        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(write_script(
                target.to_str().unwrap(),
                b"partial replacement\n",
                "invalid-mode",
            ))
            .status()
            .unwrap();
        assert!(!status.success());
        assert_eq!(std::fs::read(&target).unwrap(), b"previous script\n");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }
}
