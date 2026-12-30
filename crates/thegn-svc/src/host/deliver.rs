//! The registry-less **SshStream** delivery: stage a content-addressed
//! oci-archive locally, stream it to the host over the multiplexed control
//! channel with true byte-offset resume, verify its sha256, then load + tag it
//! `localhost/thegn/base:<digest12>`.
//!
//! A raw `podman save | ssh | podman load` pipe cannot resume (no offset
//! protocol); the staged `.partial` + `stat`-then-append design survives a
//! kill at any byte: the next run appends only the remainder. rsync
//! (`--partial --inplace`) replaces the append when both ends have it.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use thegn_core::image::{Digest, ImageRef, managed_tag};
use thegn_core::placement::Placement;

use thegn_core::transport_error::{ClassifiedErr, classify_exec, describe_exec_failure};

use super::{OciRunner, exec_argv, sha256_file_local};

/// Preserve the staged image path's intended `$HOME` expansion while treating
/// every other remote path as one literal shell operand.
fn remote_path_expr(path: &str) -> String {
    if let Some(relative) = path.strip_prefix("$HOME/") {
        format!("\"$HOME\"/{}", thegn_core::util::sh_quote(relative))
    } else {
        thegn_core::util::sh_quote(path)
    }
}

fn remote_parent_expr(path: &str) -> String {
    let parent = path.rsplit_once('/').map_or(
        ".",
        |(parent, _)| {
            if parent.is_empty() { "/" } else { parent }
        },
    );
    remote_path_expr(parent)
}

fn checked_offset(stdout: &str) -> Result<u64, String> {
    let answer = stdout.trim().lines().last().unwrap_or("").trim();
    answer
        .parse()
        .map_err(|_| format!("offset query: unparsable size {answer:?}"))
}

/// Remote staging directory for in-flight archives. The commands that create
/// it and the archive run under `umask 077`: the local cache is owner-only, so
/// the copy on a shared host must not be readable by its other users.
const REMOTE_STAGE_DIR: &str = "$HOME/.cache/thegn/oci";
/// No byte progress for this long ⇒ the transfer is stalled: kill + retryable.
const STALL_LIMIT: Duration = Duration::from_secs(120);
/// Stream chunk size.
const CHUNK: usize = 1 << 20;

/// Local content-addressed archive cache.
fn local_cache_dir() -> PathBuf {
    // An instance-owned cache root outranks the shell's `XDG_CACHE_HOME` (THE-4034).
    thegn_core::util::instance_cache_home()
        .or_else(|| std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from))
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".cache"))
                .unwrap_or_else(|| PathBuf::from("/tmp"))
        })
        .join("thegn/oci")
}

/// Ensure the content-addressed oci-archive for `image@digest` exists locally;
/// returns `(path, archive_sha256, size_bytes)`. Idempotent: a cached archive
/// with a matching recorded hash is reused as-is.
fn stage_local_archive(
    image: &ImageRef,
    digest: &Digest,
) -> Result<(PathBuf, Digest, u64), String> {
    let dir = local_cache_dir();
    stage_local_archive_with(
        &dir,
        image,
        digest,
        &mut super::local_containers_storage_prefix,
        &mut |cmd| {
            exec_argv(
                &["sh".into(), "-lc".into(), cmd.to_string()],
                Duration::from_secs(1800),
            )
            .is_ok_and(|out| out.ok)
        },
    )
}

fn stage_local_archive_with(
    dir: &Path,
    image: &ImageRef,
    digest: &Digest,
    local_storage: &mut dyn FnMut() -> Option<String>,
    exec: &mut dyn FnMut(&str) -> bool,
) -> Result<(PathBuf, Digest, u64), String> {
    thegn_core::fsperm::ensure_private_dir(dir).map_err(|e| format!("archive cache: {e}"))?;
    let private_dir =
        thegn_core::fsperm::open_private_dir(dir).map_err(|e| format!("archive cache: {e}"))?;
    let hex = &digest.as_str()["sha256:".len()..];
    let tar = dir.join(format!("{hex}.tar"));
    let sha_file = dir.join(format!("{hex}.tar.sha256"));
    let lock = private_dir
        .open_or_create_regular_nofollow(&format!("{hex}.tar.lock"))
        .map_err(|e| format!("archive cache lock: {e}"))?;
    lock.lock()
        .map_err(|e| format!("archive cache lock: {e}"))?;
    if tar.is_file()
        && let Ok(recorded) = std::fs::read_to_string(&sha_file)
        && let Ok(d) = Digest::parse(recorded.trim())
        && sha256_file_local(&tar).is_ok_and(|actual| actual == d)
    {
        let size = tar.metadata().map_err(|e| e.to_string())?.len();
        return Ok((tar, d, size));
    }
    let target = format!("{}@{}", image.name, digest);
    let name_tag = image.name_tag();
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce).map_err(|e| format!("archive cache temp name: {e}"))?;
    let random = nonce
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let attempt = format!("{}-{random}", std::process::id());
    let tmp = dir.join(format!("{hex}.tar.tmp-{attempt}"));
    let sha_tmp = dir.join(format!("{hex}.tar.sha256.tmp-{attempt}"));
    let local_storage = local_storage();
    // LOCAL container storage FIRST, by name:tag — a `just image-build`-loaded
    // image has no RepoDigest, so a `name@digest` pull would miss; staging the
    // local image directly is the fully-local, registry-free path. `podman save`
    // is the reliable rootless path; skopeo needs the store spelled out (see
    // `local_containers_storage_prefix`); docker-daemon covers a docker host.
    // Then the registry: skopeo streams straight to an archive; podman via store.
    let mut attempts: Vec<String> = Vec::new();
    let quote = thegn_core::util::sh_quote;
    attempts.push(format!(
        "podman image exists {} && podman save --format oci-archive -o {} {}",
        quote(&name_tag),
        quote(&tmp.to_string_lossy()),
        quote(&name_tag)
    ));
    if let Some(cs) = local_storage.as_deref() {
        attempts.push(format!(
            "skopeo copy {} {}",
            quote(&format!("{cs}{name_tag}")),
            quote(&format!("oci-archive:{}", tmp.display()))
        ));
    }
    attempts.push(format!(
        "skopeo copy {} {}",
        quote(&format!("docker-daemon:{name_tag}")),
        quote(&format!("oci-archive:{}", tmp.display()))
    ));
    attempts.push(format!(
        "skopeo copy {} {}",
        quote(&format!("docker://{target}")),
        quote(&format!("oci-archive:{}", tmp.display()))
    ));
    attempts.push(format!(
        "podman image exists {} || podman pull -q {}; \
         podman save --format oci-archive -o {} {}",
        quote(&target),
        quote(&target),
        quote(&tmp.to_string_lossy()),
        quote(&target)
    ));
    let result = (|| {
        let mut staged = false;
        for cmd in attempts {
            if exec(&cmd) && tmp.is_file() {
                staged = true;
                break;
            } else {
                let _ = std::fs::remove_file(&tmp); // best-effort attempt-local cleanup
            }
        }
        if !staged {
            return Err(format!(
                "no route to stage {target} — need the image in local container \
                 storage (`just image-build` / `podman pull`) or skopeo/podman with \
                 registry access"
            ));
        }
        let sha = sha256_file_local(&tmp)?;
        std::fs::write(&sha_tmp, sha.as_str())
            .map_err(|e| format!("archive cache checksum: {e}"))?;
        if tar.exists() {
            std::fs::remove_file(&tar).map_err(|e| format!("archive cache: {e}"))?;
        }
        if sha_file.exists() {
            std::fs::remove_file(&sha_file).map_err(|e| format!("archive cache checksum: {e}"))?;
        }
        std::fs::rename(&tmp, &tar).map_err(|e| format!("archive cache: {e}"))?;
        std::fs::rename(&sha_tmp, &sha_file).map_err(|e| format!("archive cache checksum: {e}"))?;
        let size = tar.metadata().map_err(|e| e.to_string())?.len();
        Ok((tar, sha, size))
    })();
    // Only this attempt's unique paths are removed. If publication stopped
    // between the archive and checksum renames, the cache check above rejects
    // the mismatched pair on the next call and stages it again.
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(&sha_tmp);
    result
}

/// The full SshStream delivery for `runner`'s host. Emits cumulative byte
/// progress through `progress(done, Some(total))`.
pub(super) fn ssh_stream(
    runner: &OciRunner,
    image: &ImageRef,
    digest: &Digest,
    rsync: bool,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), ClassifiedErr> {
    let (tar, archive_sha, total) = stage_local_archive(image, digest)?;
    let hex = &digest.as_str()["sha256:".len()..];
    let remote_partial = format!("{REMOTE_STAGE_DIR}/{hex}.tar.partial");

    // Resume offset: how much of the archive the host already holds. A flap
    // here must not burn a whole delivery attempt — retry the cheap query
    // inline. Unknown or malformed sizes are errors: appending from zero could
    // corrupt an existing partial.
    let out = thegn_core::retry::with_retry(
        "offset query",
        &thegn_core::retry::StepBudget::new(
            thegn_core::retry::ReconnectPolicy::probe(),
            Duration::from_secs(120),
        ),
        &mut |_| {},
        &mut || {},
        &mut || {
            let o = runner
                .exec(
                    // `wc -c`, not `stat -c %s`: the latter is GNU-only syntax
                    // that BSD/macOS `stat` rejects, and the old `2>/dev/null
                    // || echo 0` turned that rejection into a silent offset of
                    // 0 — which re-appends a file that was already complete.
                    &format!(
                        "umask 077 && mkdir -p -- {} && \
                         if [ -f {} ]; then size=$(wc -c < {}) || exit $?; \
                         printf '%s\\n' \"$size\"; else printf '0\\n'; fi",
                        remote_parent_expr(&remote_partial),
                        remote_path_expr(&remote_partial),
                        remote_path_expr(&remote_partial),
                    ),
                    Duration::from_secs(30),
                )
                .map_err(|f| f.cerr("offset query"))?;
            if !o.ok {
                return Err(o.cerr("offset query"));
            }
            Ok(o)
        },
    )?;
    let mut offset = checked_offset(&out.stdout).map_err(ClassifiedErr::permanent)?;
    if offset > total {
        // A stale partial from a different/older archive: restart clean.
        let out = runner
            .exec(
                &format!("rm -f -- {}", remote_path_expr(&remote_partial)),
                Duration::from_secs(30),
            )
            .map_err(|f| f.cerr("stale-partial discard"))?;
        if !out.ok {
            return Err(out.cerr("stale-partial discard"));
        }
        offset = 0;
    }
    progress(offset, Some(total));

    if offset < total {
        if rsync {
            rsync_append(runner, &tar, &remote_partial, total, progress)?;
        } else {
            cat_append(runner, &tar, &remote_partial, offset, total, progress)?;
        }
    }

    // Verify the assembled archive before anything trusts it.
    let remote_sha = sha256_file_remote(runner, &remote_partial)?;
    if remote_sha != archive_sha {
        // Corrupt assembly: discard so the retry restarts clean — retryable by
        // construction (the next attempt streams a fresh archive).
        let _ = runner.exec(
            &format!("rm -f -- {}", remote_path_expr(&remote_partial)),
            Duration::from_secs(30),
        ); // best-effort: corrupt-assembly discard; next attempt streams a fresh archive
        return Err(ClassifiedErr::transient(format!(
            "transferred archive hash mismatch (want {}, got {}) — partial discarded",
            archive_sha.short(),
            remote_sha.short()
        )));
    }

    // Load into the host runtime's image storage under the managed digest tag.
    // The command is spelled for podman OR docker (storage transport + fallback
    // binary) — see `OciRunner::load_archive_cmd`.
    let tag = managed_tag(digest);
    let load = runner.load_archive_cmd(&remote_partial, &tag)?;
    let out = runner
        .exec(&load, Duration::from_secs(900))
        .map_err(|f| f.cerr("load"))?;
    if !out.ok {
        return Err(out.cerr("load"));
    }
    Ok(())
}

/// Append the archive remainder through a remote `cat >> partial` with a
/// stall watchdog: no byte progress for `STALL_LIMIT` kills the child and
/// fails retryable — the next run resumes from the new offset.
fn cat_append(
    runner: &OciRunner,
    tar: &Path,
    remote_partial: &str,
    offset: u64,
    total: u64,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), ClassifiedErr> {
    cat_append_with_limit(
        runner,
        tar,
        remote_partial,
        offset,
        total,
        progress,
        STALL_LIMIT,
    )
}

fn cat_append_with_limit(
    runner: &OciRunner,
    tar: &Path,
    remote_partial: &str,
    offset: u64,
    total: u64,
    progress: &mut dyn FnMut(u64, Option<u64>),
    stall_limit: Duration,
) -> Result<(), ClassifiedErr> {
    use std::process::{Command, Stdio};
    let argv = runner.control_shell_argv(&format!(
        "umask 077 && cat -- >> {}",
        remote_path_expr(remote_partial)
    ));
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    thegn_core::secret_env::hand_to_self_bridge(&mut command);
    // The transfer closure runs on a supervised thread, so it owns the path.
    let tar = tar.to_path_buf();
    supervise_transfer_command(
        &mut command,
        stall_limit,
        offset,
        total,
        progress,
        "transfer: remote append",
        move |mut stdin, _stdout, sent, cancelled| {
            let mut f = std::fs::File::open(&tar)
                .map_err(|e| ClassifiedErr::permanent(format!("transfer: open: {e}")))?;
            f.seek(SeekFrom::Start(offset))
                .map_err(|e| ClassifiedErr::permanent(format!("transfer: seek: {e}")))?;
            let mut buf = vec![0u8; CHUNK];
            loop {
                let n = f
                    .read(&mut buf)
                    .map_err(|e| ClassifiedErr::permanent(format!("transfer: read: {e}")))?;
                if n == 0 {
                    return Ok(());
                }
                let mut written = 0;
                while written < n {
                    if cancelled.load(Ordering::Relaxed) {
                        return Err(ClassifiedErr::transient("transfer stopped"));
                    }
                    match stdin.write(&buf[written..n]) {
                        Ok(0) => {
                            return Err(ClassifiedErr::transient("transfer: child closed stdin"));
                        }
                        Ok(count) => {
                            written += count;
                            sent.fetch_add(count as u64, Ordering::Relaxed);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => {
                            return Err(ClassifiedErr::transient(format!(
                                "transfer: write: {error}"
                            )));
                        }
                    }
                }
            }
        },
    )
}

/// Run a configured child with a cancellable input/progress source. Child
/// polling, timeout, and reaping have one owner; the I/O worker reports each
/// successful byte write so slow but continuing transfers refresh the limit.
fn supervise_transfer_command<F>(
    command: &mut std::process::Command,
    stall_limit: Duration,
    offset: u64,
    total: u64,
    progress: &mut dyn FnMut(u64, Option<u64>),
    label: &'static str,
    transfer: F,
) -> Result<(), ClassifiedErr>
where
    F: FnOnce(
            std::process::ChildStdin,
            Option<std::process::ChildStdout>,
            Arc<AtomicU64>,
            Arc<AtomicBool>,
        ) -> Result<(), ClassifiedErr>
        + Send
        + 'static,
{
    supervise_transfer_command_with_deadline_hook(
        command,
        stall_limit,
        offset,
        total,
        progress,
        label,
        transfer,
        || {},
    )
}

#[allow(clippy::too_many_arguments)]
fn supervise_transfer_command_with_deadline_hook<F, H>(
    command: &mut std::process::Command,
    stall_limit: Duration,
    offset: u64,
    total: u64,
    progress: &mut dyn FnMut(u64, Option<u64>),
    label: &'static str,
    transfer: F,
    deadline_hook: H,
) -> Result<(), ClassifiedErr>
where
    F: FnOnce(
            std::process::ChildStdin,
            Option<std::process::ChildStdout>,
            Arc<AtomicU64>,
            Arc<AtomicBool>,
        ) -> Result<(), ClassifiedErr>
        + Send
        + 'static,
    H: FnMut(),
{
    // The transfer worker writes the payload, so stdin must always be a pipe.
    command.stdin(std::process::Stdio::piped());
    supervise_child_process_with_deadline_hook(
        command,
        stall_limit,
        offset,
        total,
        progress,
        label,
        move |stdin, stdout, sent, cancelled| {
            let stdin = stdin.ok_or_else(|| ClassifiedErr::permanent("transfer: no stdin"))?;
            transfer(stdin, stdout, sent, cancelled)
        },
        |code, stderr, permanent_255| ClassifiedErr {
            class: if code == Some(255) && permanent_255 {
                thegn_core::transport_error::ErrorClass::Permanent
            } else {
                classify_exec(code, false, stderr)
            },
            msg: describe_exec_failure(label, code, false, stderr),
        },
        deadline_hook,
    )
}

#[allow(clippy::too_many_arguments)]
fn supervise_child_process_with_deadline_hook<F, C, H>(
    command: &mut std::process::Command,
    stall_limit: Duration,
    offset: u64,
    total: u64,
    progress: &mut dyn FnMut(u64, Option<u64>),
    label: &'static str,
    worker_fn: F,
    classify_exit: C,
    mut deadline_hook: H,
) -> Result<(), ClassifiedErr>
where
    F: FnOnce(
            Option<std::process::ChildStdin>,
            Option<std::process::ChildStdout>,
            Arc<AtomicU64>,
            Arc<AtomicBool>,
        ) -> Result<(), ClassifiedErr>
        + Send
        + 'static,
    C: FnOnce(Option<i32>, &str, bool) -> ClassifiedErr,
    H: FnMut(),
{
    use std::process::Stdio;

    command.stderr(Stdio::piped());
    crate::plugin::proc::set_process_group(command);
    let mut child = command
        .spawn()
        .map_err(|error| ClassifiedErr::permanent(format!("{label}: spawn: {error}")))?;
    let stderr = TransferStderr::spawn(child.stderr.take());
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    if let Some(stdin) = &stdin
        && let Err(error) = set_pipe_nonblocking(stdin)
    {
        stop_child_group(&mut child);
        let _ = child.wait();
        let _ = stderr.finish_by(Instant::now() + Duration::from_millis(100));
        return Err(ClassifiedErr::permanent(format!(
            "{label}: configure nonblocking stdin: {error}"
        )));
    }
    if let Some(stdout) = &stdout
        && let Err(error) = set_stdout_nonblocking(stdout)
    {
        stop_child_group(&mut child);
        let _ = child.wait();
        let _ = stderr.finish_by(Instant::now() + Duration::from_millis(100));
        return Err(ClassifiedErr::permanent(format!(
            "{label}: configure nonblocking stdout: {error}"
        )));
    }
    let sent = Arc::new(AtomicU64::new(offset));
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_sent = Arc::clone(&sent);
    let worker_cancelled = Arc::clone(&cancelled);
    let worker = thegn_core::thread_name::spawn_named("thegn-dlv-io", move || {
        worker_fn(stdin, stdout, worker_sent, worker_cancelled)
    });
    let mut last_sent = offset;
    let mut last_progress = Instant::now();
    let mut timed_out = false;
    let mut exit_status = None;
    let status = loop {
        let leader_exited = observe_child_exit(&mut child, &mut exit_status)
            .map_err(|error| ClassifiedErr::permanent(format!("{label}: wait: {error}")))?;
        if leader_exited && worker.is_finished() {
            #[cfg(unix)]
            crate::plugin::proc::kill_group(child.id());
            if exit_status.is_none() {
                exit_status = Some(child.wait().map_err(|error| {
                    ClassifiedErr::permanent(format!("{label}: wait: {error}"))
                })?);
            }
            break exit_status.take().ok_or_else(|| {
                ClassifiedErr::permanent(format!("{label}: missing exit status"))
            })?;
        }
        let current = sent.load(Ordering::Relaxed);
        if current > last_sent {
            last_sent = current;
            last_progress = Instant::now();
            progress(current, Some(total));
        } else if last_progress.elapsed() >= stall_limit {
            deadline_hook();
            let current = sent.load(Ordering::Relaxed);
            if current > last_sent {
                last_sent = current;
                last_progress = Instant::now();
                progress(current, Some(total));
                continue;
            }
            let leader_exited = observe_child_exit(&mut child, &mut exit_status)
                .map_err(|error| ClassifiedErr::permanent(format!("{label}: wait: {error}")))?;
            if leader_exited && worker.is_finished() {
                #[cfg(unix)]
                crate::plugin::proc::kill_group(child.id());
                if exit_status.is_none() {
                    exit_status = Some(child.wait().map_err(|error| {
                        ClassifiedErr::permanent(format!("{label}: wait: {error}"))
                    })?);
                }
                break exit_status.take().ok_or_else(|| {
                    ClassifiedErr::permanent(format!("{label}: missing exit status"))
                })?;
            }
            timed_out = true;
            cancelled.store(true, Ordering::Relaxed);
            stop_child_group(&mut child);
            if exit_status.is_none() {
                exit_status = Some(child.wait().map_err(|error| {
                    ClassifiedErr::permanent(format!("{label}: wait: {error}"))
                })?);
            }
            break exit_status.take().ok_or_else(|| {
                ClassifiedErr::permanent(format!("{label}: missing exit status"))
            })?;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    cancelled.store(true, Ordering::Relaxed);
    let transfer_result = join_worker_by(worker, Instant::now() + Duration::from_millis(200));
    // Include a worker publication racing with process exit before classifying
    // the exit, including failed transfers which have no synthetic total.
    let current = sent.load(Ordering::Relaxed);
    if current > last_sent {
        last_sent = current;
        progress(current, Some(total));
    }
    let err = stderr.finish_by(Instant::now() + Duration::from_millis(200));
    if timed_out {
        return Err(ClassifiedErr::transient(format!(
            "{label} stalled: no progress for {}s at {last_sent}/{total} bytes",
            stall_limit.as_secs_f64()
        )));
    }
    if !status.success() {
        return Err(classify_exit(status.code(), &err.tail, err.permanent_255));
    }
    transfer_result?;
    Ok(())
}

fn stop_child_group(child: &mut std::process::Child) {
    crate::plugin::proc::kill_group(child.id());
    let _ = child.kill();
}

fn join_worker_by(
    worker: std::thread::JoinHandle<Result<(), ClassifiedErr>>,
    until: Instant,
) -> Result<(), ClassifiedErr> {
    while !worker.is_finished() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    if worker.is_finished() {
        worker
            .join()
            .unwrap_or_else(|_| Err(ClassifiedErr::permanent("transfer: I/O worker panicked")))
    } else {
        Err(ClassifiedErr::transient("transfer: I/O worker cancelled"))
    }
}

#[cfg(unix)]
fn observe_child_exit(
    child: &mut std::process::Child,
    _status: &mut Option<std::process::ExitStatus>,
) -> std::io::Result<bool> {
    crate::plugin::proc::leader_exited_nowait(child.id())
}

#[cfg(not(unix))]
fn observe_child_exit(
    child: &mut std::process::Child,
    status: &mut Option<std::process::ExitStatus>,
) -> std::io::Result<bool> {
    if status.is_none() {
        *status = child.try_wait()?;
    }
    Ok(status.is_some())
}

#[cfg(unix)]
fn set_pipe_nonblocking(pipe: &std::process::ChildStdin) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = pipe.as_raw_fd();
    // SAFETY: fcntl only reads and updates flags for this live pipe descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(unix))]
fn set_pipe_nonblocking(_pipe: &std::process::ChildStdin) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_stdout_nonblocking(pipe: &std::process::ChildStdout) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = pipe.as_raw_fd();
    // SAFETY: fcntl only reads and updates flags for this live pipe descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(unix))]
fn set_stdout_nonblocking(_pipe: &std::process::ChildStdout) -> std::io::Result<()> {
    Ok(())
}

/// A continuously drained stderr tail. Its finish deadline prevents a child
/// descendant that inherited stderr from holding transfer completion open.
struct TransferStderr {
    bytes: Arc<Mutex<Vec<u8>>>,
    cancelled: Arc<AtomicBool>,
    permanent_255: Arc<AtomicBool>,
    reader: std::thread::JoinHandle<()>,
}

impl TransferStderr {
    fn spawn(pipe: Option<std::process::ChildStderr>) -> Self {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&bytes);
        let cancelled = Arc::new(AtomicBool::new(false));
        let reader_cancelled = Arc::clone(&cancelled);
        let permanent_255 = Arc::new(AtomicBool::new(false));
        let reader_permanent_255 = Arc::clone(&permanent_255);
        let reader = thegn_core::thread_name::spawn_named("thegn-dlv-err", move || {
            let Some(mut pipe) = pipe else { return };
            if set_stderr_nonblocking(&pipe).is_err() {
                return;
            }
            let mut buf = [0u8; 4096];
            let mut evidence = String::new();
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if reader_cancelled.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                    Ok(n) => {
                        evidence.push_str(&String::from_utf8_lossy(&buf[..n]).to_lowercase());
                        if [
                            "permission denied",
                            "host key verification failed",
                            "could not resolve hostname",
                            "no matching host key",
                            "too many authentication failures",
                            "no route to host",
                            "name or service not known",
                        ]
                        .iter()
                        .any(|pattern| evidence.contains(pattern))
                        {
                            reader_permanent_255.store(true, Ordering::Relaxed);
                        }
                        if evidence.len() > 128 {
                            // Cut on a character boundary: the lossy decode can
                            // hold multi-byte text (localized or non-ASCII
                            // stderr), and `String::drain` panics inside one.
                            let mut cut = evidence.len() - 64;
                            while !evidence.is_char_boundary(cut) {
                                cut += 1;
                            }
                            evidence.drain(..cut);
                        }
                        let Ok(mut tail) = kept.lock() else { break };
                        tail.extend_from_slice(&buf[..n]);
                        if tail.len() > 8192 {
                            let excess = tail.len() - 8192;
                            tail.drain(..excess);
                        }
                    }
                }
            }
        });
        Self {
            bytes,
            cancelled,
            permanent_255,
            reader,
        }
    }

    fn finish_by(self, until: Instant) -> StderrResult {
        while !self.reader.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.cancelled.store(true, Ordering::Relaxed);
        let join_until = Instant::now() + Duration::from_millis(100);
        while !self.reader.is_finished() && Instant::now() < join_until {
            std::thread::sleep(Duration::from_millis(2));
        }
        let captured = self
            .bytes
            .lock()
            .map(|bytes| bytes.clone())
            .unwrap_or_default();
        if self.reader.is_finished() {
            let _ = self.reader.join();
        }
        StderrResult {
            tail: String::from_utf8_lossy(&captured).into_owned(),
            permanent_255: self.permanent_255.load(Ordering::Relaxed),
        }
    }
}

struct StderrResult {
    tail: String,
    permanent_255: bool,
}

#[cfg(unix)]
fn set_stderr_nonblocking(pipe: &std::process::ChildStderr) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = pipe.as_raw_fd();
    // SAFETY: fcntl only reads and updates flags for this live pipe descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(unix))]
fn set_stderr_nonblocking(_pipe: &std::process::ChildStderr) -> std::io::Result<()> {
    Ok(())
}

/// rsync `--partial --inplace` variant: sturdier resume; progress scraped from
/// `--info=progress2` lines.
/// rsync exit codes that mean the *transport* (not the data) failed — worth a
/// retry on a flaky link: 10 socket I/O, 12 protocol stream, 30 timeout, plus
/// ssh's own 255.
fn rsync_class(code: Option<i32>, stderr: &str) -> thegn_core::transport_error::ErrorClass {
    match code {
        Some(10) | Some(12) | Some(30) => thegn_core::transport_error::ErrorClass::Transient,
        _ => classify_exec(code, false, stderr),
    }
}

fn rsync_class_with_evidence(
    code: Option<i32>,
    stderr: &str,
    permanent_255: bool,
) -> thegn_core::transport_error::ErrorClass {
    if code == Some(255) && permanent_255 {
        thegn_core::transport_error::ErrorClass::Permanent
    } else {
        rsync_class(code, stderr)
    }
}

fn rsync_append(
    runner: &OciRunner,
    tar: &Path,
    remote_partial: &str,
    total: u64,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), ClassifiedErr> {
    use std::process::Stdio;
    let Placement::Ssh(p) = runner.placement() else {
        return Err("rsync delivery needs an ssh reach".into());
    };
    let ssh_cmd = {
        let mut v = vec!["ssh".to_string()];
        v.extend(p.ssh_base(true));
        thegn_core::util::sh_join(&v)
    };
    // The remote path is under $HOME — rsync expands it remotely when
    // unquoted relative; strip the $HOME/ prefix into a relative path.
    let remote_rel = remote_partial.replace("$HOME/", "");
    let mut command = rsync_command(&ssh_cmd, tar, &rsync_remote(p, &remote_rel));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    supervise_rsync_command(&mut command, total, progress, STALL_LIMIT)
}

/// The `--rsync-path` value: how the remote host starts the rsync server. rsync
/// reaches it over its own ssh command, outside `control_shell_argv`, so this
/// repeats the probe's lookup (`sh -l`, then the shared PATH prelude). Profile
/// output goes to stderr so it cannot corrupt the protocol on stdout. The
/// remote login shell parses this, so it stays single-quoted words.
fn remote_rsync_path() -> String {
    format!(
        r#"/bin/sh -c 'exec sh -lc "$0" rsync "$@" 3>&1 1>&2' '{}exec rsync "$@" 1>&3 3>&-'"#,
        thegn_core::remote::REMOTE_PATH_PRELUDE
    )
}

/// The rsync invocation, pinned to the C locale. rsync groups the
/// `--info=progress2` byte counter with the locale's separator (`1.234.567`
/// where the decimal point is a comma); the progress reader only understands
/// comma groups, so a localized counter would never appear to advance and the
/// stall watchdog would kill a healthy transfer. The C locale also keeps the
/// ssh and rsync diagnostics the error classifier matches in English.
fn rsync_command(ssh_cmd: &str, tar: &Path, remote: &str) -> std::process::Command {
    let mut command = std::process::Command::new("rsync");
    command
        .env("LC_ALL", "C")
        .arg("--partial")
        .arg("--inplace")
        .arg("--info=progress2")
        .arg("--rsync-path")
        .arg(remote_rsync_path())
        .arg("-e")
        .arg(ssh_cmd)
        .arg(tar)
        .arg(remote);
    command
}

fn parse_rsync_progress(line: &[u8]) -> Option<u64> {
    let line = String::from_utf8_lossy(line);
    let bytes: String = line
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(|c| c.is_ascii_digit())
        .collect();
    bytes.parse().ok()
}

fn supervise_rsync_command(
    command: &mut std::process::Command,
    total: u64,
    progress: &mut dyn FnMut(u64, Option<u64>),
    stall_limit: Duration,
) -> Result<(), ClassifiedErr> {
    use std::process::Stdio;

    command.stdin(Stdio::null()).stdout(Stdio::piped());
    supervise_child_process_with_deadline_hook(
        command,
        stall_limit,
        0,
        total,
        progress,
        "rsync",
        move |_stdin, stdout, observed, cancelled| {
            let Some(mut stdout) = stdout else {
                return Err(ClassifiedErr::permanent("rsync: no stdout"));
            };
            let mut token = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                match stdout.read(&mut byte) {
                    Ok(0) => return Ok(()),
                    Ok(_) if byte[0] == b'\r' => token.clear(),
                    Ok(_) if byte[0].is_ascii_digit() || byte[0] == b',' => {
                        token.push(byte[0]);
                    }
                    Ok(_) if !token.is_empty() => {
                        if let Some(count) = parse_rsync_progress(&token) {
                            let _ = observed.try_update(
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                                |current| (count > current).then_some(count),
                            );
                        }
                        token.clear();
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if cancelled.load(Ordering::Relaxed) {
                            return Err(ClassifiedErr::transient(
                                "rsync progress reader cancelled",
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) => {
                        return Err(ClassifiedErr::transient(format!("rsync stdout: {error}")));
                    }
                }
            }
        },
        |code, stderr, permanent_255| ClassifiedErr {
            class: rsync_class_with_evidence(code, stderr, permanent_255),
            msg: describe_exec_failure("rsync", code, false, stderr),
        },
        || {},
    )?;
    progress(total, Some(total));
    Ok(())
}

fn rsync_remote(placement: &thegn_core::placement::SshPlacement, path: &str) -> String {
    format!("{}:{path}", placement.file_transfer_host())
}

/// sha256 of a remote file with a bounded command deadline.
fn sha256_file_remote(runner: &OciRunner, remote_path: &str) -> Result<Digest, ClassifiedErr> {
    let out = runner
        .exec(
            &format!("sha256sum < {}", remote_path_expr(remote_path)),
            Duration::from_secs(300),
        )
        .map_err(|f| f.cerr("verify"))?;
    if !out.ok {
        return Err(out.cerr("verify"));
    }
    Digest::from_hex(out.stdout.split_whitespace().next().unwrap_or(""))
        .map_err(|e| ClassifiedErr::permanent(format!("verify: {e}")))
}

fn discard_remote_file(runner: &OciRunner, remote_path: &str, label: &str) -> Result<(), String> {
    let out = runner
        .exec(
            &format!("rm -f -- {}", remote_path_expr(remote_path)),
            Duration::from_secs(30),
        )
        .map_err(|f| f.msg(label))?;
    if !out.ok {
        return Err(out.msg(label));
    }
    Ok(())
}

/// Public seam kept for reuse by future volume-tarball delivery: stream any
/// staged file to the host with offset resume (the image path above).
pub fn stream_archive_over_ssh(
    runner: &OciRunner,
    local: &Path,
    remote_path: &str,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), String> {
    let total = local.metadata().map_err(|e| e.to_string())?.len();
    let path_expr = remote_path_expr(remote_path);
    let parent_expr = remote_parent_expr(remote_path);
    let out = runner
        .exec(
            &format!(
                "umask 077 && mkdir -p -- {parent_expr} && \
                 if [ -f {path_expr} ]; then size=$(wc -c < {path_expr}) || exit $?; \
                 printf 'present\\n%s\\n' \"$size\"; \
                 else printf 'missing\\n0\\n'; fi"
            ),
            Duration::from_secs(30),
        )
        .map_err(|f| f.msg("offset query"))?;
    stream_archive_from_probe(runner, local, remote_path, total, out, progress)
}

fn stream_archive_from_probe(
    runner: &OciRunner,
    local: &Path,
    remote_path: &str,
    total: u64,
    out: super::ExecOut,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), String> {
    // An unknown offset must never read as 0: `cat >>` would then append the
    // whole file after whatever the remote already holds.
    if !out.ok {
        return Err(out.msg("offset query"));
    }
    let mut destination_exists = out.stdout.lines().next() == Some("present");
    let mut offset = checked_offset(&out.stdout)?;
    let local_sha = sha256_file_local(local)?;
    let mut used_clean_resend = false;
    if offset > total {
        // A stale, longer file from a different source: it can never become
        // this file by appending, so restart clean rather than report done.
        discard_remote_file(runner, remote_path, "stale remote discard")?;
        destination_exists = false;
        offset = 0;
        used_clean_resend = true;
    }
    if offset == total && (total > 0 || destination_exists) {
        if sha256_file_remote(runner, remote_path).map_err(|error| error.msg)? == local_sha {
            progress(total, Some(total));
            return Ok(());
        }
        discard_remote_file(runner, remote_path, "mismatched remote discard")?;
        offset = 0;
        used_clean_resend = true;
    }
    if offset < total || total == 0 {
        cat_append(runner, local, remote_path, offset, total, progress).map_err(|e| e.msg)?;
    }
    if sha256_file_remote(runner, remote_path).map_err(|error| error.msg)? == local_sha {
        if total == 0 {
            progress(0, Some(0));
        }
        return Ok(());
    }
    if used_clean_resend {
        discard_remote_file(runner, remote_path, "unverified resend discard")?;
        return Err("verify: clean resend hash mismatch".into());
    }

    // A resumed prefix may have been corrupted. Discard it and make one clean
    // transfer attempt before returning a checksum failure.
    discard_remote_file(runner, remote_path, "corrupt remote discard")?;
    cat_append(runner, local, remote_path, 0, total, progress).map_err(|e| e.msg)?;
    let resent_sha = sha256_file_remote(runner, remote_path).map_err(|error| error.msg)?;
    if resent_sha != local_sha {
        discard_remote_file(runner, remote_path, "unverified resend discard")?;
        return Err(format!(
            "verify: clean resend hash mismatch (want {}, got {})",
            local_sha.short(),
            resent_sha.short()
        ));
    }
    if total == 0 {
        progress(0, Some(0));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn rsync_append_remote_operand_brackets_ipv6_host() {
        let placement = thegn_core::placement::SshPlacement::plain(
            "me@2001:db8::7".into(),
            2222,
            false,
            thegn_core::placement::TransportKind::Ssh,
        );
        assert_eq!(
            rsync_remote(&placement, ".cache/thegn/image.partial"),
            "me@[2001:db8::7]:.cache/thegn/image.partial"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rsync_supervisor_reports_flushed_increase_before_stdout_closes() {
        let mut command = fake_command(
            "printf '\\r100 10%% '; sleep 0.15; \\
            printf '\\r200 20%% '; sleep 0.12; exit 0",
        );
        let mut seen = Vec::new();
        let start = Instant::now();
        let result = supervise_rsync_command(
            &mut command,
            1000,
            &mut |done, _| seen.push(done),
            Duration::from_millis(200),
        );
        assert!(
            result.is_ok(),
            "flushed increase should refresh the watchdog"
        );
        assert_eq!(seen, vec![100, 200, 1000]);
        assert!(start.elapsed() < Duration::from_millis(400));
    }

    #[cfg(unix)]
    #[test]
    fn rsync_supervisor_duplicate_reports_do_not_refresh_the_watchdog() {
        let mut command = fake_command(
            "printf '\\r100 10%% '; i=0; while [ $i -lt 12 ]; do \\
             sleep 0.05; printf '\\r100 10%% '; i=$((i + 1)); done",
        );
        let start = Instant::now();
        let result = supervise_rsync_command(
            &mut command,
            1000,
            &mut |_, _| {},
            Duration::from_millis(120),
        );
        assert!(result.as_ref().is_err_and(|error| error.is_transient()));
        assert!(start.elapsed() < Duration::from_millis(350));
    }

    #[cfg(unix)]
    #[test]
    fn rsync_supervisor_times_out_when_descendant_keeps_stdout_open() {
        let dir = tmpdir("rsync-retained-pipe");
        let marker = dir.join("outside-group-finished");
        let mut command = fake_command(&format!(
            "setsid sh -c 'sleep 0.5; : > {}' & \\
             printf '\\r1 1%% '; sleep 5",
            marker.display()
        ));
        let start = Instant::now();
        let result = supervise_rsync_command(
            &mut command,
            100,
            &mut |_, _| {},
            Duration::from_millis(100),
        );
        assert!(result.as_ref().is_err_and(|error| error.is_transient()));
        assert!(start.elapsed() < Duration::from_millis(600));
        assert!(
            !marker.exists(),
            "detached writer should still be pending at return"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rsync_supervisor_drains_stderr_and_preserves_transport_classification() {
        let mut command = fake_command(
            "printf '\\r1 1%% '; printf 'Permission denied\\n' >&2; \\
             i=0; while [ $i -lt 20000 ]; do printf 'noise\\n' >&2; \\
             i=$((i + 1)); done; printf 'latest diagnostic\\n' >&2; exit 255",
        );
        let error =
            supervise_rsync_command(&mut command, 0, &mut |_, _| {}, Duration::from_secs(30))
                .expect_err("fake rsync exits with a transport error");
        assert_eq!(
            error.class,
            thegn_core::transport_error::ErrorClass::Permanent
        );
        assert!(error.msg.contains("latest diagnostic"), "{}", error.msg);
    }

    #[cfg(unix)]
    #[test]
    fn stderr_tail_survives_multibyte_text_across_the_evidence_window() {
        // 202 bytes whose trim point (len - 64) lands inside a two-byte
        // character; the unfixed trim panicked the stderr reader there, which
        // stopped the drain and lost every later diagnostic.
        let noise = format!("a{}b", "\u{e9}".repeat(100));
        let mut command = fake_command(&format!(
            "printf '%s' '{noise}' >&2; sleep 0.1; \\
             printf 'latest diagnostic\\n' >&2; exit 1"
        ));
        let error =
            supervise_rsync_command(&mut command, 0, &mut |_, _| {}, Duration::from_secs(30))
                .expect_err("fake rsync exits unsuccessfully");
        assert!(error.msg.contains("latest diagnostic"), "{}", error.msg);
    }

    #[test]
    fn rsync_command_pins_the_c_locale_for_its_progress_counter() {
        let command = rsync_command("ssh", Path::new("/tmp/image.tar"), "build-host-1:x.partial");
        let locale = command
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new("LC_ALL"))
            .and_then(|(_, value)| value);
        assert_eq!(locale, Some(std::ffi::OsStr::new("C")));
        // A localized counter is exactly what the reader cannot follow.
        assert_eq!(parse_rsync_progress(b"1,234,567"), Some(1_234_567));
    }

    #[cfg(unix)]
    #[test]
    fn rsync_server_launch_finds_an_rsync_only_the_prelude_reaches() {
        // Regression: the probe found such an rsync, but the transfer started
        // the server with ssh's own PATH and could not.
        let home = tempfile::tempdir().expect("remote home");
        let bin = home.path().join(".cargo/bin");
        std::fs::create_dir_all(&bin).expect("create fake bin");
        let rsync = bin.join("rsync");
        std::fs::write(&rsync, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").expect("write fake rsync");
        thegn_core::fsperm::make_executable_for_test(&rsync).expect("make fake rsync executable");
        std::fs::write(home.path().join(".profile"), "echo profile-noise\n")
            .expect("write profile");

        let command = rsync_command("ssh", Path::new("/tmp/image.tar"), "build-host-1:x.partial");
        let mut args = command.get_args();
        args.find(|arg| *arg == std::ffi::OsStr::new("--rsync-path"))
            .expect("--rsync-path is passed");
        let rsync_path = args
            .next()
            .and_then(std::ffi::OsStr::to_str)
            .expect("--rsync-path value");
        // What the remote login shell receives: the value, then the server args.
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("{rsync_path} --server 'a b'"))
            .envs(thegn_core::testenv::state_env_all(home.path()))
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("run the remote launch");
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "--server\na b\n");
    }

    #[cfg(unix)]
    #[test]
    fn rsync_supervisor_flushes_final_progress_before_failed_exit() {
        let mut command = fake_command("printf '\\r40 40%% '; exit 1");
        let mut seen = Vec::new();
        let error = supervise_rsync_command(
            &mut command,
            1000,
            &mut |done, total| seen.push((done, total)),
            Duration::from_secs(1),
        )
        .expect_err("fake rsync exits unsuccessfully");
        assert_eq!(
            error.class,
            thegn_core::transport_error::ErrorClass::Permanent
        );
        assert!(
            seen.contains(&(40, Some(1000))),
            "final progress missing: {seen:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rsync_supervisor_reports_total_after_success() {
        let mut command = fake_command("printf '40 40%%\\r'");
        let mut seen = Vec::new();
        supervise_rsync_command(
            &mut command,
            100,
            &mut |done, total| seen.push((done, total)),
            Duration::from_secs(1),
        )
        .expect("fake rsync succeeds");
        assert_eq!(seen.last(), Some(&(100, Some(100))));
    }

    #[test]
    fn local_cache_dir_is_thegn_scoped() {
        let d = local_cache_dir();
        assert!(d.ends_with("thegn/oci"), "{d:?}");
    }

    /// A Local-placement runner turns `control_shell_argv` into a plain local
    /// `sh -lc`, so the streaming append machinery can be exercised end-to-end
    /// against the real filesystem — same code path a remote ssh channel runs.
    fn local_runner() -> OciRunner {
        OciRunner::new(Placement::Local)
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tg-deliver-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d); // best-effort: test tmp cleanup
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fake_input(
        payload: Vec<u8>,
    ) -> impl FnOnce(
        std::process::ChildStdin,
        Option<std::process::ChildStdout>,
        Arc<AtomicU64>,
        Arc<AtomicBool>,
    ) -> Result<(), ClassifiedErr>
    + Send
    + 'static {
        move |mut stdin, _stdout, sent, cancelled| {
            let mut offset = 0;
            while offset < payload.len() {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(ClassifiedErr::transient("fake transfer cancelled"));
                }
                match stdin.write(&payload[offset..]) {
                    Ok(0) => return Err(ClassifiedErr::transient("fake child closed stdin")),
                    Ok(count) => {
                        offset += count;
                        sent.fetch_add(count as u64, Ordering::Relaxed);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => return Err(ClassifiedErr::transient(error.to_string())),
                }
            }
            Ok(())
        }
    }

    fn fake_command(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script);
        command
    }

    fn run_staging_command(cmd: &str, functions: &str) -> bool {
        if !cfg!(unix) {
            return false;
        }
        Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("{functions}\n{cmd}"))
            .status()
            .is_ok_and(|status| status.success())
    }

    #[test]
    fn stage_local_archive_preserves_podman_argv_for_quoted_cache_path() {
        if !cfg!(unix) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("archive cache 'quoted");
        let log = temp.path().join("podman argv.log");
        let log_literal = thegn_core::util::sh_quote(&log.to_string_lossy());
        let functions = format!(
            "podman() {{\n  printf '%s\\n' \"$@\" >> {log_literal}\n  \
             if [ \"$1\" = image ]; then return 0; fi\n  \
             if [ \"$1\" = save ]; then\n    \
               shift; while [ \"$1\" != -o ]; do shift; done; shift\n    \
               printf archive > \"$1\"; return 0\n  \
             fi\n  return 1\n}}"
        );
        let image = ImageRef::parse("registry.example/team/image:tag").unwrap();
        let digest = Digest::parse(
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .unwrap();

        let staged = stage_local_archive_with(&cache, &image, &digest, &mut || None, &mut |cmd| {
            run_staging_command(cmd, &functions)
        })
        .unwrap();

        let args: Vec<String> = std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let expected_save_prefix = [
            "save".to_string(),
            "--format".to_string(),
            "oci-archive".to_string(),
            "-o".to_string(),
        ];
        let save = args
            .windows(expected_save_prefix.len())
            .position(|window| window == expected_save_prefix.as_slice())
            .expect("podman save arguments were preserved");
        let tmp = PathBuf::from(&args[save + 4]);
        assert_eq!(tmp.parent(), Some(cache.as_path()));
        let filename = tmp.file_name().unwrap().to_string_lossy();
        let suffix = filename
            .strip_prefix(&format!(
                "{}.tar.tmp-{}-",
                &digest.as_str()["sha256:".len()..],
                std::process::id()
            ))
            .expect("podman output filename contains digest and PID");
        assert!(!suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(args[save + 5], "registry.example/team/image:tag");
        assert_eq!(std::fs::read(staged.0).unwrap(), b"archive");
    }

    #[test]
    fn stage_local_archive_preserves_composed_skopeo_argv_operands() {
        if !cfg!(unix) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("archive cache 'quoted");
        let log = temp.path().join("skopeo argv.log");
        let log_literal = thegn_core::util::sh_quote(&log.to_string_lossy());
        let functions = format!(
            "podman() {{ return 1; }}\nskopeo() {{\n  \
             printf '%s\\n' \"$@\" >> {log_literal}\n  \
             for arg do last=$arg; done\n  \
             out=${{last#oci-archive:}}\n  \
             printf archive > \"$out\"\n}}"
        );
        let image = ImageRef::parse("registry.example/team/image:tag").unwrap();
        let digest = Digest::parse(
            "sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
        )
        .unwrap();
        let source = "containers-storage:[overlay@/graph's root+run root]";

        let staged = stage_local_archive_with(
            &cache,
            &image,
            &digest,
            &mut || Some(source.to_string()),
            &mut |cmd| run_staging_command(cmd, &functions),
        )
        .unwrap();

        let args: Vec<String> = std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(args[0], "copy");
        assert_eq!(args[1], format!("{source}registry.example/team/image:tag"));
        let tmp = args[2]
            .strip_prefix("oci-archive:")
            .expect("skopeo output uses oci-archive transport");
        let tmp = Path::new(tmp);
        assert_eq!(tmp.parent(), Some(cache.as_path()));
        let filename = tmp.file_name().unwrap().to_string_lossy();
        let suffix = filename
            .strip_prefix(&format!(
                "{}.tar.tmp-{}-",
                &digest.as_str()["sha256:".len()..],
                std::process::id()
            ))
            .expect("skopeo output filename contains digest and PID");
        assert!(!suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(std::fs::read(staged.0).unwrap(), b"archive");
    }

    #[test]
    fn stage_local_archive_parses_digest_for_backslash_cache_path() {
        if !cfg!(unix) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("archive\\cache");
        let image = ImageRef::parse("registry.example/team/image:tag").unwrap();
        let digest = Digest::parse(
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        let functions = "podman() {\n  if [ \"$1\" = image ]; then return 0; fi\n  \
            if [ \"$1\" = save ]; then\n    \
              shift; while [ \"$1\" != -o ]; do shift; done; shift\n    \
              printf archive > \"$1\"; return 0\n  \
            fi\n  return 1\n}";

        let staged = stage_local_archive_with(&cache, &image, &digest, &mut || None, &mut |cmd| {
            run_staging_command(cmd, functions)
        })
        .unwrap();

        assert!(staged.0.is_file());
        let recorded = std::fs::read_to_string(cache.join(format!(
            "{}.tar.sha256",
            &digest.as_str()["sha256:".len()..]
        )))
        .unwrap();
        assert!(Digest::parse(recorded.trim()).is_ok());
    }

    #[test]
    fn stage_local_archive_lock_is_owner_only() {
        if !cfg!(unix) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let image = ImageRef::parse("registry.example/team/image:tag").unwrap();
        let digest = Digest::parse(
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        let functions = "podman() { if [ \"$1\" = image ]; then return 0; fi; \\
            if [ \"$1\" = save ]; then shift; while [ \"$1\" != -o ]; do shift; done; shift; \\
            printf archive > \"$1\"; return 0; fi; return 1; }";
        stage_local_archive_with(&cache, &image, &digest, &mut || None, &mut |cmd| {
            run_staging_command(cmd, functions)
        })
        .unwrap();
        let lock = cache.join(format!("{}.tar.lock", &digest.as_str()["sha256:".len()..]));
        assert_eq!(thegn_core::fsperm::mode_bits(&lock).unwrap(), Some(0o600));
    }

    #[cfg(unix)]
    #[test]
    fn stage_local_archive_rejects_symlink_at_lock_path() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        thegn_core::fsperm::ensure_private_dir(&cache).unwrap();
        let image = ImageRef::parse("registry.example/team/image:tag").unwrap();
        let digest = Digest::parse(
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        let hex = &digest.as_str()["sha256:".len()..];
        let target = temp.path().join("lock-target");
        std::fs::write(&target, b"untouched").unwrap();
        std::os::unix::fs::symlink(&target, cache.join(format!("{hex}.tar.lock"))).unwrap();

        assert!(
            stage_local_archive_with(&cache, &image, &digest, &mut || None, &mut |_| false)
                .is_err()
        );
        assert_eq!(std::fs::read(target).unwrap(), b"untouched");
    }

    #[test]
    fn stage_local_archive_serializes_concurrent_producers_per_digest() {
        if !cfg!(unix) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let image = ImageRef::parse("registry.example/team/image:tag").unwrap();
        let digest = Digest::parse(
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        let producers = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (producer_entered_tx, producer_entered_rx) = std::sync::mpsc::channel();
        let (release_producer_tx, release_producer_rx) = std::sync::mpsc::channel();
        let release_producer_rx = std::sync::Arc::new(std::sync::Mutex::new(release_producer_rx));
        let (waiter_started_tx, waiter_started_rx) = std::sync::mpsc::channel();
        let functions = r#"podman() {
  if [ "$1" = image ]; then return 0; fi
  if [ "$1" = save ]; then
    shift; while [ "$1" != -o ]; do shift; done; shift
    printf complete-archive > "$1"; return 0
  fi
  return 1
}"#;
        let first_cache = cache.clone();
        let first_image = image.clone();
        let first_digest = digest.clone();
        let first_producers = std::sync::Arc::clone(&producers);
        let first_release = std::sync::Arc::clone(&release_producer_rx);
        let first = std::thread::spawn(move || {
            stage_local_archive_with(
                &first_cache,
                &first_image,
                &first_digest,
                &mut || None,
                &mut |cmd| {
                    first_producers.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if cmd.contains("podman save") {
                        if producer_entered_tx.send(()).is_err() {
                            return false;
                        }
                        if first_release.lock().unwrap().recv().is_err() {
                            return false;
                        }
                    }
                    run_staging_command(cmd, functions)
                },
            )
        });
        let producer_wait = producer_entered_rx.recv_timeout(std::time::Duration::from_secs(2));
        if producer_wait.is_err() {
            let released = release_producer_tx.send(()).is_ok();
            assert!(released, "release channel should still be connected");
            if first.join().is_err() {
                panic!("first staging caller panicked before reaching its gate");
            }
            panic!("first producer did not reach its gate");
        }

        let second_cache = cache.clone();
        let second_image = image.clone();
        let second_digest = digest.clone();
        let second_producers = std::sync::Arc::clone(&producers);
        let second = std::thread::spawn(move || {
            if waiter_started_tx.send(()).is_err() {
                return Err("waiter start channel closed".to_string());
            }
            stage_local_archive_with(
                &second_cache,
                &second_image,
                &second_digest,
                &mut || None,
                &mut |cmd| {
                    second_producers.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    run_staging_command(cmd, functions)
                },
            )
        });
        let waiter_started = waiter_started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_ok();
        let lock_is_contended = (|| {
            let private_dir = thegn_core::fsperm::open_private_dir(&cache).ok()?;
            let lock = private_dir
                .open_or_create_regular_nofollow(&format!(
                    "{}.tar.lock",
                    &digest.as_str()["sha256:".len()..]
                ))
                .ok()?;
            Some(matches!(
                lock.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ))
        })()
        .unwrap_or(false);
        let released = release_producer_tx.send(()).is_ok();
        assert!(released, "release channel should still be connected");
        assert!(
            waiter_started,
            "second staging caller should start before release"
        );
        assert!(
            lock_is_contended,
            "digest lock should be held while producer is gated"
        );

        let first = first.join().unwrap().unwrap();
        let second = second.join().unwrap().unwrap();

        assert_eq!(producers.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(first.0, second.0);
        assert_eq!(std::fs::read(&first.0).unwrap(), b"complete-archive");
        assert_eq!(first.1, sha256_file_local(&first.0).unwrap());
        assert_eq!(first.1, second.1);
        assert_eq!(first.2, second.2);
        let recorded = std::fs::read_to_string(first.0.with_extension("tar.sha256")).unwrap();
        assert_eq!(Digest::parse(recorded.trim()).unwrap(), first.1);
    }

    #[test]
    fn stage_local_archive_failed_producer_retries_incomplete_pair_and_reuses_publication() {
        if !cfg!(unix) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let image = ImageRef::parse("registry.example/team/image:tag").unwrap();
        let digest = Digest::parse(
            "sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
        )
        .unwrap();

        let hex = &digest.as_str()["sha256:".len()..];
        let unrelated_tmp = cache.join("unrelated.tar.tmp-preserve");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(&unrelated_tmp, b"keep").unwrap();
        let partial_writer = "podman() { if [ \"$1\" = image ]; then return 0; fi; \\
            if [ \"$1\" = save ]; then shift; while [ \"$1\" != -o ]; do shift; done; shift; \\
            printf partial-archive > \"$1\"; return 0; fi; return 1; }";
        let failed = stage_local_archive_with(&cache, &image, &digest, &mut || None, &mut |cmd| {
            if cmd.contains("podman save") {
                assert!(run_staging_command(cmd, partial_writer));
                false
            } else {
                false
            }
        });
        assert!(failed.is_err());
        assert!(
            std::fs::read_dir(&cache)
                .unwrap()
                .filter_map(Result::ok)
                .all(|entry| !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{hex}.tar.tmp-"))
                    && !entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(&format!("{hex}.tar.sha256.tmp-")))
        );
        assert_eq!(std::fs::read(&unrelated_tmp).unwrap(), b"keep");

        let private_dir = thegn_core::fsperm::open_private_dir(&cache).unwrap();
        let probe = private_dir
            .open_or_create_regular_nofollow(&format!("{hex}.tar.lock"))
            .unwrap();
        assert!(
            probe.try_lock().is_ok(),
            "failure must release the digest lock"
        );
        drop(probe);

        let archive = cache.join(format!("{hex}.tar"));
        std::fs::write(&archive, b"stale-archive").unwrap();
        let wrong_checksum = Digest::parse(
            "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap();
        assert_ne!(sha256_file_local(&archive).unwrap(), wrong_checksum);
        std::fs::write(
            cache.join(format!("{hex}.tar.sha256")),
            wrong_checksum.as_str(),
        )
        .unwrap();

        let functions = r#"podman() {
  if [ "$1" = image ]; then return 0; fi
  if [ "$1" = save ]; then
    shift; while [ "$1" != -o ]; do shift; done; shift
    printf retry-archive > "$1"; return 0
  fi
  return 1
}"#;
        let staged = stage_local_archive_with(&cache, &image, &digest, &mut || None, &mut |cmd| {
            run_staging_command(cmd, functions)
        })
        .unwrap();
        assert_eq!(std::fs::read(&staged.0).unwrap(), b"retry-archive");
        assert_eq!(staged.1, sha256_file_local(&staged.0).unwrap());
        let recorded = std::fs::read_to_string(staged.0.with_extension("tar.sha256")).unwrap();
        assert_eq!(Digest::parse(recorded.trim()).unwrap(), staged.1);

        let reused = stage_local_archive_with(&cache, &image, &digest, &mut || None, &mut |_| {
            panic!("published archive pair should be reused")
        })
        .unwrap();
        assert_eq!(reused, staged);
    }

    #[test]
    fn cat_append_streams_whole_file_with_progress() {
        let dir = tmpdir("whole");
        let src = dir.join("src.bin");
        let payload: Vec<u8> = (0..3 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src, &payload).unwrap();
        let dst = dir.join("dst.partial");
        let mut seen = Vec::new();
        cat_append(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            0,
            payload.len() as u64,
            &mut |done, total| seen.push((done, total)),
        )
        .expect("append succeeds");
        assert_eq!(std::fs::read(&dst).unwrap(), payload, "byte-identical");
        assert_eq!(
            seen.last().unwrap().0,
            payload.len() as u64,
            "progress reached the end"
        );
        assert_eq!(seen.last().unwrap().1, Some(payload.len() as u64));
    }

    #[test]
    fn cat_append_resumes_from_offset_appending_only_the_remainder() {
        // The CHAOS case, distilled: a killed transfer left a partial at N
        // bytes; the next run must append ONLY the remainder and assemble a
        // byte-identical file.
        let dir = tmpdir("resume");
        let src = dir.join("src.bin");
        let payload: Vec<u8> = (0..2 * 1024 * 1024u32).map(|i| (i % 239) as u8).collect();
        std::fs::write(&src, &payload).unwrap();
        let dst = dir.join("dst.partial");
        let cut = 700 * 1024usize; // "killed" mid-transfer at 700 KiB
        std::fs::write(&dst, &payload[..cut]).unwrap();

        let mut first_progress = None;
        cat_append(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            cut as u64,
            payload.len() as u64,
            &mut |done, _| {
                first_progress.get_or_insert(done);
            },
        )
        .expect("resume succeeds");
        assert_eq!(std::fs::read(&dst).unwrap(), payload, "assembled correctly");
        assert!(
            first_progress.unwrap() > cut as u64,
            "streaming started FROM the offset (remainder only), got {first_progress:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn transfer_supervisor_bounds_a_blocked_write_and_preserves_partial() {
        let dir = tmpdir("blocked-write");
        let partial = dir.join("dst.partial");
        std::fs::write(&partial, b"already received").unwrap();
        let command_script = format!(
            "head -c 4096 >> {}; sleep 5",
            thegn_core::util::sh_quote(&partial.to_string_lossy())
        );
        let mut command = fake_command(&command_script);
        let start = Instant::now();
        let result = supervise_transfer_command(
            &mut command,
            Duration::from_millis(100),
            16,
            16 + 8 * 1024 * 1024,
            &mut |_, _| {},
            "fake transfer",
            fake_input(vec![7; 8 * 1024 * 1024]),
        );
        assert!(result.as_ref().is_err_and(|error| error.is_transient()));
        assert!(start.elapsed() < Duration::from_secs(2));
        let retained = std::fs::read(partial).unwrap();
        assert!(retained.starts_with(b"already received"));
        assert!(retained.len() > b"already received".len());
    }

    #[cfg(unix)]
    #[test]
    fn transfer_supervisor_times_out_after_stdin_eof_and_reaps_child() {
        let mut command = fake_command("cat >/dev/null; sleep 5");
        let start = Instant::now();
        let result = supervise_transfer_command(
            &mut command,
            Duration::from_millis(100),
            700,
            703,
            &mut |_, _| {},
            "fake transfer",
            fake_input(b"xyz".to_vec()),
        );
        assert!(result.as_ref().is_err_and(|error| error.is_transient()));
        assert!(start.elapsed() < Duration::from_secs(2));
        // The supervisor returns only after wait() reaps the child.
    }

    #[cfg(unix)]
    #[test]
    fn transfer_supervisor_refreshes_stall_limit_for_each_byte_progress() {
        let mut command = fake_command("cat >/dev/null");
        let mut seen = Vec::new();
        let slow_input = |mut stdin: std::process::ChildStdin,
                          _stdout: Option<std::process::ChildStdout>,
                          sent: Arc<AtomicU64>,
                          cancelled: Arc<AtomicBool>| {
            for byte in b"abc" {
                std::thread::sleep(Duration::from_millis(100));
                if cancelled.load(Ordering::Relaxed) {
                    return Err(ClassifiedErr::transient("slow transfer cancelled"));
                }
                stdin
                    .write_all(&[*byte])
                    .map_err(|error| ClassifiedErr::transient(error.to_string()))?;
                sent.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        };
        supervise_transfer_command(
            &mut command,
            Duration::from_millis(200),
            0,
            3,
            &mut |done, _| seen.push(done),
            "fake transfer",
            slow_input,
        )
        .expect("ongoing byte progress refreshes the stall limit");
        assert_eq!(seen.last(), Some(&3));
    }

    #[cfg(unix)]
    #[test]
    fn transfer_supervisor_keeps_the_final_diagnostic_after_noisy_stderr() {
        let mut command = fake_command(
            "i=0; while [ $i -lt 20000 ]; do printf 'x\\n' >&2; i=$((i + 1)); done; \
             printf 'Permission denied\\n' >&2; exit 255",
        );
        let result = supervise_transfer_command(
            &mut command,
            Duration::from_secs(2),
            0,
            0,
            &mut |_, _| {},
            "fake transfer",
            fake_input(Vec::new()),
        );
        let error = result.expect_err("fake child exits with an error");
        assert!(error.msg.contains("Permission denied"), "{}", error.msg);
    }

    #[cfg(unix)]
    #[test]
    fn transfer_supervisor_prefers_reap_when_exit_and_expiry_are_ready_together() {
        let dir = tmpdir("exit-expiry-race");
        let ready = dir.join("exit-now");
        let script = format!(
            "while [ ! -e {} ]; do sleep 0.001; done; exit 0",
            thegn_core::util::sh_quote(&ready.to_string_lossy())
        );
        let mut command = fake_command(&script);
        let result = supervise_transfer_command_with_deadline_hook(
            &mut command,
            Duration::ZERO,
            0,
            0,
            &mut |_, _| {},
            "fake transfer",
            fake_input(Vec::new()),
            || {
                std::fs::write(&ready, b"exit").unwrap();
                std::thread::sleep(Duration::from_millis(20));
            },
        );
        assert!(result.is_ok(), "reaped success must win over deadline kill");
    }

    #[test]
    fn stream_archive_over_ssh_replaces_a_stale_longer_remote_file() {
        let dir = tmpdir("stale-longer");
        let src = dir.join("src.bin");
        let payload = vec![3u8; 64 * 1024];
        std::fs::write(&src, &payload).unwrap();
        let dst = dir.join("dst.tar");
        // A leftover from an older, larger archive at the same path.
        std::fs::write(&dst, vec![9u8; payload.len() * 2]).unwrap();
        stream_archive_over_ssh(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            &mut |_, _| {},
        )
        .expect("stale file is replaced");
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            payload,
            "a longer stale file must not be reported as the delivered archive"
        );
    }

    #[test]
    fn stream_archive_over_ssh_replaces_a_same_size_mismatch() {
        let dir = tmpdir("same-size-mismatch");
        let src = dir.join("src.bin");
        let payload = b"verified archive bytes".to_vec();
        std::fs::write(&src, &payload).unwrap();
        let dst = dir.join("dst.tar");
        std::fs::write(&dst, vec![9u8; payload.len()]).unwrap();

        stream_archive_over_ssh(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            &mut |_, _| {},
        )
        .expect("same-size mismatch is replaced");

        assert_eq!(std::fs::read(&dst).unwrap(), payload);
    }

    #[test]
    fn stream_archive_over_ssh_resumes_a_valid_shorter_prefix() {
        let dir = tmpdir("valid-short-prefix");
        let src = dir.join("src.bin");
        let payload = b"verified archive bytes".to_vec();
        std::fs::write(&src, &payload).unwrap();
        let dst = dir.join("dst.tar");
        std::fs::write(&dst, &payload[..8]).unwrap();
        let witness = dir.join("partial-witness");
        std::fs::hard_link(&dst, &witness).unwrap();

        stream_archive_over_ssh(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            &mut |_, _| {},
        )
        .expect("valid prefix resumes");

        assert_eq!(std::fs::read(&dst).unwrap(), payload);
        assert_eq!(std::fs::read(&witness).unwrap(), payload);
    }

    #[test]
    fn stream_archive_over_ssh_restarts_from_zero_for_a_corrupt_prefix() {
        let dir = tmpdir("corrupt-short-prefix");
        let src = dir.join("src.bin");
        let payload = b"verified archive bytes".to_vec();
        std::fs::write(&src, &payload).unwrap();
        let dst = dir.join("dst.tar");
        let mut corrupt_prefix = payload[..8].to_vec();
        corrupt_prefix[0] ^= 0xff;
        std::fs::write(&dst, corrupt_prefix).unwrap();

        stream_archive_over_ssh(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            &mut |_, _| {},
        )
        .expect("corrupt prefix is discarded and resent");

        assert_eq!(std::fs::read(&dst).unwrap(), payload);
    }

    #[test]
    fn stream_archive_over_ssh_treats_destination_as_literal_shell_path() {
        let dir = tmpdir("literal-destination");
        let src = dir.join("src.bin");
        let payload = b"replacement archive".to_vec();
        std::fs::write(&src, &payload).unwrap();
        let neighbor = dir.join("neighbor");
        std::fs::write(&neighbor, b"keep me").unwrap();
        let dst = format!(
            "{}; touch {}; #.tar",
            dir.join("nested dir/dst").display(),
            neighbor.display()
        );
        std::fs::create_dir_all(Path::new(&dst).parent().unwrap()).unwrap();
        std::fs::write(&dst, vec![9u8; payload.len() + 1]).unwrap();

        stream_archive_over_ssh(&local_runner(), &src, &dst, &mut |_, _| {})
            .expect("literal destination is replaced");

        assert_eq!(std::fs::read(&dst).unwrap(), payload);
        assert_eq!(std::fs::read(&neighbor).unwrap(), b"keep me".to_vec());
    }

    /// The staged copy lands on a host other users may share: neither the
    /// staging directory nor the archive may be group/world accessible.
    #[cfg(unix)]
    #[test]
    fn stream_archive_over_ssh_creates_owner_only_destination() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmpdir("private-destination");
        let src = dir.join("src.bin");
        std::fs::write(&src, b"archive bytes").unwrap();
        let stage = dir.join("stage");
        let dst = stage.join("archive.tar");

        stream_archive_over_ssh(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            &mut |_, _| {},
        )
        .expect("fresh destination is streamed");

        assert_eq!(std::fs::read(&dst).unwrap(), b"archive bytes".to_vec());
        for path in [&stage, &dst] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{path:?} has mode {mode:o}");
        }
    }

    #[test]
    fn stream_archive_over_ssh_verifies_destination_with_backslash_and_newline() {
        let dir = tmpdir("escaped-destination");
        let src = dir.join("src.bin");
        let payload = b"replacement archive".to_vec();
        std::fs::write(&src, &payload).unwrap();
        let dst = format!("{}\\\narchive.tar", dir.display());
        std::fs::write(&dst, vec![9u8; payload.len() + 1]).unwrap();

        stream_archive_over_ssh(&local_runner(), &src, &dst, &mut |_, _| {})
            .expect("escaped literal destination is replaced and verified");

        assert_eq!(std::fs::read(&dst).unwrap(), payload);
    }

    #[cfg(unix)]
    #[test]
    fn stream_archive_over_ssh_hashes_the_exact_non_utf8_source_path() {
        use std::os::unix::ffi::OsStringExt;

        let dir = tmpdir("non-utf8-source");
        let src = dir.join(std::ffi::OsString::from_vec(b"source-\xff.bin".to_vec()));
        let payload = b"source at the original non-UTF-8 path".to_vec();
        std::fs::write(&src, &payload).unwrap();
        let dst = dir.join("dst.tar");

        stream_archive_over_ssh(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            &mut |_, _| {},
        )
        .expect("exact non-UTF-8 source path is hashed and transferred");

        assert_eq!(std::fs::read(&dst).unwrap(), payload);
    }

    #[test]
    fn stream_archive_over_ssh_hashes_a_dash_prefixed_relative_source() {
        let dir = tmpdir("dash-source");
        let src = PathBuf::from(format!("-tg-stream-source-{}.bin", std::process::id()));
        let payload = b"source whose relative name starts with a dash".to_vec();
        std::fs::write(&src, &payload).unwrap();
        let dst = dir.join("dst.tar");

        let result = stream_archive_over_ssh(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            &mut |_, _| {},
        );
        let transferred = std::fs::read(&dst);
        let cleanup = std::fs::remove_file(&src);

        result.expect("dash-prefixed source is passed as a literal pathname");
        assert_eq!(transferred.unwrap(), payload);
        cleanup.expect("temporary relative source is removed");
    }

    #[test]
    fn stream_archive_over_ssh_replaces_stale_destination_with_empty_file() {
        let dir = tmpdir("empty-source");
        let src = dir.join("empty.bin");
        std::fs::write(&src, b"").unwrap();
        let dst = dir.join("dst.tar");
        std::fs::write(&dst, b"old nonempty archive").unwrap();

        let mut done_at = None;
        stream_archive_over_ssh(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            &mut |done, total| done_at = Some((done, total)),
        )
        .expect("empty source replaces stale destination");

        assert_eq!(std::fs::read(&dst).unwrap(), Vec::<u8>::new());
        assert_eq!(done_at, Some((0, Some(0))));

        let witness = dir.join("empty-witness");
        std::fs::hard_link(&dst, &witness).unwrap();
        #[cfg(unix)]
        let original_identity = {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::metadata(&dst).unwrap();
            (metadata.dev(), metadata.ino())
        };
        let mut reused_completion = None;
        stream_archive_over_ssh(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            &mut |done, total| reused_completion = Some((done, total)),
        )
        .expect("matching empty destination is reused");
        assert_eq!(reused_completion, Some((0, Some(0))));
        assert_eq!(std::fs::read(&witness).unwrap(), Vec::<u8>::new());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::metadata(&dst).unwrap();
            assert_eq!((metadata.dev(), metadata.ino()), original_identity);
        }
    }

    #[test]
    fn checked_offset_rejects_failed_or_malformed_probe_output() {
        assert!(checked_offset("").is_err());
        assert!(checked_offset("not a size").is_err());
        assert_eq!(checked_offset("  12  \n").unwrap(), 12);
    }

    #[test]
    fn failed_or_malformed_probe_does_not_append_to_existing_destination() {
        let dir = tmpdir("invalid-offset");
        let src = dir.join("src.bin");
        std::fs::write(&src, b"new archive bytes").unwrap();
        let dst = dir.join("existing.partial");
        let existing = b"existing partial";
        std::fs::write(&dst, existing).unwrap();

        for probe in [
            super::super::ExecOut {
                ok: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "wc failed".into(),
            },
            super::super::ExecOut {
                ok: true,
                code: Some(0),
                stdout: "not-a-size\n".into(),
                stderr: String::new(),
            },
        ] {
            assert!(
                stream_archive_from_probe(
                    &local_runner(),
                    &src,
                    &dst.to_string_lossy(),
                    17,
                    probe,
                    &mut |_, _| {},
                )
                .is_err()
            );
            assert_eq!(std::fs::read(&dst).unwrap(), existing.to_vec());
        }
    }

    #[test]
    fn cat_append_reports_the_remote_failure_not_a_transient_stall() {
        let dir = tmpdir("remote-fail");
        let src = dir.join("src.bin");
        // Larger than a pipe buffer, so our writes hit the broken pipe.
        let payload = vec![1u8; 3 * 1024 * 1024];
        std::fs::write(&src, &payload).unwrap();
        let dst = dir.join("missing-dir/dst.partial");
        let err = cat_append(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            0,
            payload.len() as u64,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(
            err.class,
            thegn_core::transport_error::ErrorClass::Permanent,
            "{err}"
        );
        assert!(err.msg.contains("remote append"), "{err}");
    }

    #[test]
    fn stream_archive_over_ssh_is_offset_aware_and_idempotent() {
        let dir = tmpdir("stream");
        let src = dir.join("src.bin");
        let payload = vec![7u8; 512 * 1024];
        std::fs::write(&src, &payload).unwrap();
        let dst = dir.join("nested/dir/dst.tar");

        // Fresh: full copy (creates parent dirs).
        let mut ticks = 0;
        stream_archive_over_ssh(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            &mut |_, _| {
                ticks += 1;
            },
        )
        .expect("fresh stream");
        assert_eq!(std::fs::read(&dst).unwrap(), payload);
        assert!(ticks > 0);

        // Complete file already there: a no-op that still reports completion.
        let witness = dir.join("complete-witness");
        std::fs::hard_link(&dst, &witness).unwrap();
        #[cfg(unix)]
        let original_identity = {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::metadata(&dst).unwrap();
            (metadata.dev(), metadata.ino())
        };
        let mut done_at = None;
        stream_archive_over_ssh(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            &mut |d, _| {
                done_at = Some(d);
            },
        )
        .expect("idempotent re-run");
        assert_eq!(done_at, Some(payload.len() as u64));
        assert_eq!(std::fs::read(&dst).unwrap(), payload, "not double-appended");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::metadata(&dst).unwrap();
            assert_eq!((metadata.dev(), metadata.ino()), original_identity);
        }
        assert_eq!(std::fs::read(&witness).unwrap(), payload);
    }
}
