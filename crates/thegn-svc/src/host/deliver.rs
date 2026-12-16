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
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// Remote staging directory for in-flight archives.
const REMOTE_STAGE_DIR: &str = "$HOME/.cache/thegn/oci";
/// No byte progress for this long ⇒ the transfer is stalled: kill + retryable.
const STALL_LIMIT: Duration = Duration::from_secs(120);
/// Stream chunk size.
const CHUNK: usize = 1 << 20;

/// Local content-addressed archive cache.
fn local_cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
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
                        "mkdir -p -- {} && \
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
    let out = runner
        .exec(
            &format!(
                "sha256sum -- {} | awk '{{print $1}}'",
                remote_path_expr(&remote_partial)
            ),
            Duration::from_secs(300),
        )
        .map_err(|f| f.cerr("verify"))?;
    if !out.ok {
        return Err(out.cerr("verify"));
    }
    let remote_sha = Digest::from_hex(out.stdout.trim().lines().last().unwrap_or("").trim())
        .map_err(|e| format!("verify: {e}"))?;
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
    cat_append_with_limit(runner, tar, remote_partial, offset, total, progress, STALL_LIMIT)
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
    let argv =
        runner.control_shell_argv(&format!("cat -- >> {}", remote_path_expr(remote_partial)));
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ClassifiedErr::permanent(format!("transfer: spawn: {e}")))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| ClassifiedErr::permanent("transfer: no stdin"))?;

    let stderr = child.stderr.take().ok_or_else(|| ClassifiedErr::permanent("transfer: no stderr"))?;
    let stderr_thread = thegn_core::thread_name::spawn_named("thegn-dlv-stderr", move || {
        let mut reader = stderr;
        let mut kept = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => kept.extend_from_slice(&buf[..n.min(8192usize.saturating_sub(kept.len()))]),
            }
        }
        String::from_utf8_lossy(&kept).into_owned()
    });
    let child = Arc::new(Mutex::new(child));
    // Stall watchdog: a side thread kills the child when the byte counter
    // hasn't moved for STALL_LIMIT (a blocked write can't time itself out).
    let sent = Arc::new(AtomicU64::new(offset));
    // Set by the watchdog when it kills the child, so the resulting broken
    // pipe / signal exit is reported as the retryable stall it is.
    let stalled = Arc::new(AtomicBool::new(false));
    let watchdog = {
        let sent = Arc::clone(&sent);
        let child = Arc::clone(&child);
        let stalled = Arc::clone(&stalled);
        thegn_core::thread_name::spawn_named("thegn-dlv-wdog", move || {
            let mut last = sent.load(Ordering::Relaxed);
            let mut last_change = Instant::now();
            loop {
                std::thread::sleep(Duration::from_millis(10));
                let Ok(mut child) = child.lock() else { return };
                if child.try_wait().ok().flatten().is_some() { return; }
                let now = sent.load(Ordering::Relaxed);
                if now != last {
                    last = now;
                    last_change = Instant::now();
                } else if last_change.elapsed() >= stall_limit {
                    stalled.store(true, Ordering::Relaxed);
                    // best-effort: kill the stalled ssh child; the write side
                    // then errors out and reports the stall.
                    let _ = child.kill();
                    return;
                }
            }
        })
    };

    let stream = (|| -> Result<(), ClassifiedErr> {
        let mut f = std::fs::File::open(tar)
            .map_err(|e| ClassifiedErr::permanent(format!("transfer: open: {e}")))?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| ClassifiedErr::permanent(format!("transfer: seek: {e}")))?;
        let mut buf = vec![0u8; CHUNK];
        let mut cursor = offset;
        loop {
            let n = f
                .read(&mut buf)
                .map_err(|e| ClassifiedErr::permanent(format!("transfer: read: {e}")))?;
            if n == 0 {
                break;
            }
            // A mid-stream write failure IS the flaky-link case (channel died,
            // stall-watchdog kill): transient — the partial resumes next try.
            stdin.write_all(&buf[..n]).map_err(|e| {
                ClassifiedErr::transient(format!(
                    "transfer stalled or channel died at {cursor}/{total} bytes: {e}"
                ))
            })?;
            cursor += n as u64;
            sent.store(cursor, Ordering::Relaxed);
            progress(cursor, Some(total));
        }
        stdin
            .flush()
            .map_err(|e| ClassifiedErr::transient(format!("transfer: flush: {e}")))?;
        Ok(())
    })();
    drop(stdin); // close the pipe so the remote cat finishes
    let status = loop {
        let status = child
            .lock()
            .map_err(|_| ClassifiedErr::permanent("transfer: child lock poisoned"))?
            .try_wait()
            .map_err(|e| ClassifiedErr::permanent(format!("transfer: wait: {e}")))?;
        if let Some(status) = status {
            break status;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let _ = watchdog.join(); // best-effort: join failure (thread panic) must not mask the transfer error
    if stalled.load(Ordering::Relaxed) {
        return Err(ClassifiedErr::transient(format!(
            "transfer stalled: no progress for {}s at {}/{total} bytes",
            stall_limit.as_secs(),
            sent.load(Ordering::Relaxed)
        )));
    }
    // A remote append that exited on its own (unwritable path, disk full,
    // ssh refusal) is the real cause of any broken pipe on our side: report
    // its exit and stderr, not a generic transient "channel died".
    let err = stderr_thread.join().unwrap_or_default();
    if !status.success() {
        return Err(ClassifiedErr {
            class: classify_exec(status.code(), false, &err),
            msg: describe_exec_failure("transfer: remote append", status.code(), false, &err),
        });
    }
    stream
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

fn rsync_append(
    runner: &OciRunner,
    tar: &Path,
    remote_partial: &str,
    total: u64,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), ClassifiedErr> {
    use std::io::BufRead;
    use std::process::{Command, Stdio};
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
    let mut child = Command::new("rsync")
        .arg("--partial")
        .arg("--inplace")
        .arg("--info=progress2")
        .arg("-e")
        .arg(&ssh_cmd)
        .arg(tar)
        .arg(rsync_remote(p, &remote_rel))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ClassifiedErr::permanent(format!("rsync: spawn: {e}")))?;
    if let Some(out) = child.stdout.take() {
        // progress2 lines: "  123,456,789  42%  ..." (\r-separated).
        let reader = std::io::BufReader::new(out);
        for chunk in reader.split(b'\r') {
            let Ok(chunk) = chunk else { break };
            let line = String::from_utf8_lossy(&chunk);
            let bytes: String = line
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == ',')
                .filter(|c| c.is_ascii_digit())
                .collect();
            if let Ok(done) = bytes.parse::<u64>()
                && done > 0
            {
                progress(done, Some(total));
            }
        }
    }
    let status = child
        .wait()
        .map_err(|e| ClassifiedErr::permanent(format!("rsync: wait: {e}")))?;
    if !status.success() {
        let mut err = String::new();
        if let Some(mut r) = child.stderr.take() {
            let _ = r.read_to_string(&mut err); // best-effort: read error just truncates captured output
        }
        return Err(ClassifiedErr {
            class: rsync_class(status.code(), &err),
            msg: describe_exec_failure("rsync", status.code(), false, &err),
        });
    }
    progress(total, Some(total));
    Ok(())
}

fn rsync_remote(placement: &thegn_core::placement::SshPlacement, path: &str) -> String {
    format!("{}:{path}", placement.file_transfer_host())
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
                "mkdir -p -- {parent_expr} && \
                 if [ -f {path_expr} ]; then size=$(wc -c < {path_expr}) || exit $?; \
                 printf '%s\\n' \"$size\"; else printf '0\\n'; fi"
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
    let path_expr = remote_path_expr(remote_path);
    let mut offset = checked_offset(&out.stdout)?;
    if offset > total {
        // A stale, longer file from a different source: it can never become
        // this file by appending, so restart clean rather than report done.
        let out = runner
            .exec(&format!("rm -f -- {path_expr}"), Duration::from_secs(30))
            .map_err(|f| f.msg("stale remote discard"))?;
        if !out.ok {
            return Err(out.msg("stale remote discard"));
        }
        offset = 0;
    }
    if offset == total {
        if total == 0 {
            let out = runner
                .exec(&format!(": > {path_expr}"), Duration::from_secs(30))
                .map_err(|f| f.msg("empty destination creation"))?;
            if !out.ok {
                return Err(out.msg("empty destination creation"));
            }
        }
        progress(total, Some(total));
        return Ok(());
    }
    cat_append(runner, local, remote_path, offset, total, progress).map_err(|e| e.msg)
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

    #[test]
    fn stream_archive_over_ssh_replaces_stale_destination_with_empty_file() {
        let dir = tmpdir("empty-source");
        let src = dir.join("empty.bin");
        std::fs::write(&src, b"").unwrap();
        let dst = dir.join("dst.tar");
        std::fs::write(&dst, b"old nonempty archive").unwrap();

        stream_archive_over_ssh(
            &local_runner(),
            &src,
            &dst.to_string_lossy(),
            &mut |_, _| {},
        )
        .expect("empty source replaces stale destination");

        assert_eq!(std::fs::read(&dst).unwrap(), Vec::<u8>::new());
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
    }
}
