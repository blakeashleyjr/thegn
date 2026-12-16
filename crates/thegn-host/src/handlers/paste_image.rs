//! Explicit-action clipboard **image** paste (THE-24).
//!
//! When the user pastes and the clipboard holds an image (and, for the `"+`
//! register, no text), thegn reads that image **once**, size-gates it, drops it
//! as a generated-name PNG, and hands the file's path back to the event loop to
//! paste into the focused pane through the normal bracketed-paste hardening.
//!
//! - **Local pane** → a 0600 file in a 0700 dir under `$XDG_RUNTIME_DIR/thegn/
//!   paste` (fallback `$XDG_STATE_HOME/thegn/paste`); the absolute path is pasted.
//! - **Remote/provider pane** → the bytes stream over the worktree's **existing**
//!   `GitLoc` control channel (`sh_command` + stdin; no scp/sftp), landing in a
//!   confined drop dir in the user's own account on the remote; the **remote**
//!   path is pasted.
//!
//! Everything here runs OFF the event loop (a `spawn_blocking` worker): the
//! clipboard read, the size gate, the local write or ssh stream, and the sweep.
//! The outcome rides a channel + a `TerminalWaker` pulse; only the final paste
//! (pane input ⇒ `Panes` damage) and any status message (chrome ⇒ `Full`) touch
//! the loop. **The clipboard is read only inside this worker, only when the user
//! invoked a paste — never on a timer, at startup, on focus, or from a watcher.**
//! Image bytes are never logged (byte counts and outcomes only).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::task;

use thegn_core::config::ClipboardConfig;
use thegn_core::paste_drop;
use thegn_core::remote::GitLoc;

const REMOTE_DROP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const REMOTE_DROP_OUTPUT_CAP: u64 = 4096;

/// The result of one paste-image worker run, applied on the event loop.
#[derive(Debug)]
pub(crate) enum PasteImageOutcome {
    /// The image landed; paste `path` into pane `pane`. `remote` and `bytes` are
    /// for the (content-free) status line only.
    Pasted {
        pane: u32,
        path: String,
        remote: bool,
        bytes: usize,
    },
    /// The clipboard held no readable image (or no clipboard tool is installed).
    NoImage,
    /// A clipboard reader did not finish within the read deadline.
    ReadTimedOut,
    /// The image exceeded `max_image_bytes`; nothing was written or sent.
    /// `bytes` is `None` when the read stopped at the cap, so the full size
    /// is unknown.
    TooLarge { bytes: Option<u64>, cap: u64 },
    /// The write or transfer failed; `reason` is safe to show (no image content).
    Failed { reason: String },
}

/// Spawn the off-loop worker: read the clipboard image, gate it, drop it (local
/// or remote), sweep stale drops, and send a [`PasteImageOutcome`] + waker pulse.
///
/// `worktree` is the focused tab's worktree path (used to resolve the pane's
/// `GitLoc` **off-loop** — `GitLoc::for_worktree_checked` opens the DB); `pane` is echoed
/// back so the loop pastes into the right pane even if focus moved.
pub(crate) fn spawn(
    worktree: PathBuf,
    pane: u32,
    cfg: ClipboardConfig,
    tx: tokio_mpsc::UnboundedSender<PasteImageOutcome>,
    waker: TerminalWaker,
) {
    task::spawn_blocking(move || {
        // User-visible (the pasted path lands in the pane) but not blocking — the
        // keystroke already returned. Declared per-task: tokio reuses blocking
        // threads across QoS classes.
        let _qos = crate::platform::qos::scoped(crate::platform::qos::Qos::Utility);
        let outcome = run(&worktree, pane, &cfg);
        if tx.send(outcome).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

/// The whole worker body, factored out so it is straight-line and testable in
/// parts. Never reads the clipboard unless called (i.e. only from [`spawn`]).
fn run(worktree: &Path, pane: u32, cfg: &ClipboardConfig) -> PasteImageOutcome {
    // The read itself stops at `max_image_bytes + 1` and kills the tool, so an
    // oversized clipboard never lands in memory whole.
    let bytes = match crate::clipboard::read_image(cfg.max_image_bytes) {
        crate::clipboard::ImageRead::Png(bytes) => bytes,
        crate::clipboard::ImageRead::TooLarge => {
            return PasteImageOutcome::TooLarge {
                bytes: None,
                cap: cfg.max_image_bytes,
            };
        }
        crate::clipboard::ImageRead::Missing => return PasteImageOutcome::NoImage,
        crate::clipboard::ImageRead::Timeout => return PasteImageOutcome::ReadTimedOut,
    };
    // Size gate FIRST — before a single byte is written locally or leaves the
    // machine. This is the hard exfiltration bound.
    let len = bytes.len() as u64;
    if paste_drop::over_limit(len, cfg.max_image_bytes) {
        return PasteImageOutcome::TooLarge {
            bytes: Some(len),
            cap: cfg.max_image_bytes,
        };
    }

    let name = drop_filename();
    // Resolving the location opens the DB — correctly off-loop here.
    let n = bytes.len();
    let result = drop_bytes(worktree, cfg, &name, &bytes);
    match result {
        Ok((path, remote)) => {
            tracing::debug!(target: "thegn::paste", bytes = n, remote, "clipboard image dropped");
            PasteImageOutcome::Pasted {
                pane,
                path,
                remote,
                bytes: n,
            }
        }
        Err(reason) => PasteImageOutcome::Failed { reason },
    }
}

fn drop_bytes(
    worktree: &Path,
    cfg: &ClipboardConfig,
    name: &str,
    bytes: &[u8],
) -> Result<(String, bool), String> {
    validate_png(bytes)?;
    // Match the old resolver's lossy path spelling while retaining the
    // checked DB read. `for_worktree_checked` rejects non-UTF-8 paths itself.
    let worktree_path = worktree.to_string_lossy();
    let loc = GitLoc::for_worktree_checked(Path::new(worktree_path.as_ref())).map_err(|error| {
        format!(
            "paste refused: cannot read where this worktree lives ({error}); the image was not written"
        )
    })?;
    if loc.is_remote() {
        remote_drop(&loc, cfg, name, bytes).map(|path| (path, true))
    } else {
        local_drop(cfg, name, bytes).map(|path| (path, false))
    }
}

/// Decode the complete PNG before writing it. Bound the dimensions and decoder
/// allocation because a small compressed image can expand into a large raster.
fn validate_png(bytes: &[u8]) -> Result<(), String> {
    const MAX_DIMENSION: u32 = 16_384;
    const MAX_PIXELS: u64 = 64 * 1024 * 1024;
    const MAX_ALLOCATION: u64 = 256 * 1024 * 1024;

    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| format!("clipboard PNG is invalid: {error}"))?;
    if reader.format() != Some(image::ImageFormat::Png) {
        return Err("clipboard image is not a PNG".into());
    }
    let (width, height) = reader
        .into_dimensions()
        .map_err(|error| format!("clipboard PNG is invalid: {error}"))?;
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(format!(
            "clipboard PNG dimensions {width}x{height} exceed the decode limit"
        ));
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| format!("clipboard PNG is invalid: {error}"))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_ALLOCATION);
    reader.limits(limits);
    reader
        .decode()
        .map(|_| ())
        .map_err(|error| format!("clipboard PNG is invalid: {error}"))
}

/// The drop filename — the e2e freeze pins it (generated names are volatile);
/// otherwise `img-<utc-ms>-<6 rand>.png`.
fn drop_filename() -> String {
    if let Some(name) = crate::e2e_freeze::paste_image_name() {
        return name;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    paste_drop::generated_name(now_ms, &rand_token(6))
}

/// A short random alphanumeric token (CSPRNG) for the generated name — never
/// derived from clipboard metadata.
fn rand_token(len: usize) -> String {
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut raw = vec![0u8; len];
    // best-effort: a failed CSPRNG read just yields the zero-seed token; the
    // millisecond timestamp already disambiguates, so a collision is astronomically
    // unlikely and would only overwrite one same-ms drop.
    let _ = getrandom::fill(raw.as_mut_slice());
    raw.iter()
        .map(|b| ALPHABET[(*b as usize) % 36] as char)
        .collect()
}

/// The local drop directory: `$XDG_RUNTIME_DIR/thegn/paste` (preferred — tmpfs,
/// user-private) or `$XDG_STATE_HOME/thegn/paste`.
fn local_drop_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(thegn_core::util::xdg_state_home)
        .join("thegn")
        .join("paste")
}

/// Write the image to the local drop dir (0700 dir, 0600 file), sweep stale
/// drops, and return the absolute path. Errors are `String`s safe to surface.
fn local_drop(cfg: &ClipboardConfig, name: &str, bytes: &[u8]) -> Result<String, String> {
    write_drop_to_dir(&local_drop_dir(), cfg.keep_hours, name, bytes)
}

/// The dir-explicit core of [`local_drop`], so the write/perms/sweep are
/// unit-testable against a tmp dir without touching the process environment.
fn write_drop_to_dir(
    dir: &Path,
    keep_hours: u64,
    name: &str,
    bytes: &[u8],
) -> Result<String, String> {
    // Restrict the DIRECTORY first, then write inside it. `fsperm` tightens
    // perms *after* creation, so a file created first would sit at the umask
    // default for a moment; doing the dir first means that window is inside an
    // owner-only directory and nobody else can traverse in to see it.
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    thegn_core::fsperm::restrict_dir_to_owner(dir)
        .map_err(|e| format!("restrict {}: {e}", dir.display()))?;
    sweep_local(dir, keep_hours);
    let path = dir.join(name);
    write_drop_file(&path, bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(path.to_string_lossy().into_owned())
}

/// Create the drop file **exclusively** (`create_new`, i.e. `O_EXCL`) and then
/// restrict it to the owner. The caller has already made the parent dir
/// owner-only, so the brief pre-`restrict` window is unreachable by anyone else;
/// `O_EXCL` additionally refuses to follow a pre-planted symlink or reuse an
/// existing inode. A same-name leftover (the e2e-frozen name, a retry) is
/// removed first — it can only be one of our own drops in our own dir.
fn write_drop_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    let mut f = match opts.open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(path)?;
            opts.open(path)?
        }
        other => other?,
    };
    f.write_all(bytes)?;
    thegn_core::fsperm::restrict_to_owner(path)
}

/// Captured output and process result from one remote drop command.
struct DriveOutcome {
    success: bool,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

fn read_capped(mut r: impl Read, cap: u64) -> String {
    let mut buf = Vec::new();
    if let Err(error) = (&mut r).take(cap).read_to_end(&mut buf) {
        tracing::debug!(target: "thegn::paste", error = %error, "remote drop output read failed");
    }
    if let Err(error) = std::io::copy(&mut r, &mut std::io::sink()) {
        tracing::debug!(target: "thegn::paste", error = %error, "remote drop output drain failed");
    }
    String::from_utf8_lossy(&buf).into_owned()
}

// off-loop: this driver runs inside the paste worker; process waits are bounded
// and stay off the event loop.
#[expect(clippy::disallowed_methods)]
fn drive_child(
    mut cmd: std::process::Command,
    payload: &[u8],
    timeout: std::time::Duration,
    cap: u64,
) -> Result<DriveOutcome, String> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|error| format!("ssh spawn: {error}"))?;
    let deadline = std::time::Instant::now() + timeout;

    let Some(mut stdin) = child.stdin.take() else {
        if let Err(error) = child.kill() {
            tracing::debug!(target: "thegn::paste", %error, "remote drop child kill failed");
        }
        if let Err(error) = child.wait() {
            tracing::debug!(target: "thegn::paste", %error, "remote drop child wait failed");
        }
        return Err("no stdin pipe".to_string());
    };
    let Some(stdout) = child.stdout.take() else {
        if let Err(error) = child.kill() {
            tracing::debug!(target: "thegn::paste", %error, "remote drop child kill failed");
        }
        if let Err(error) = child.wait() {
            tracing::debug!(target: "thegn::paste", %error, "remote drop child wait failed");
        }
        return Err("no stdout pipe".to_string());
    };
    let Some(stderr) = child.stderr.take() else {
        if let Err(error) = child.kill() {
            tracing::debug!(target: "thegn::paste", %error, "remote drop child kill failed");
        }
        if let Err(error) = child.wait() {
            tracing::debug!(target: "thegn::paste", %error, "remote drop child wait failed");
        }
        return Err("no stderr pipe".to_string());
    };

    // The independent workers let a full input pipe and either full output pipe
    // make progress at the same time.
    let payload = payload.to_vec();
    let writer = thegn_core::thread_name::spawn_named("thegn-paste-in", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        // best-effort: a short write here is EPIPE — the remote died mid-stream
        // — and that already surfaces as a non-zero child status below.
        if let Err(error) = stdin.write_all(&payload) {
            tracing::debug!(target: "thegn::paste", %error, "remote drop input write failed");
        }
        // Drop closes the pipe → the remote `cat` sees EOF and finishes.
    });
    let stdout_reader = thegn_core::thread_name::spawn_named("thegn-paste-out", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        read_capped(stdout, cap)
    });
    let stderr_reader = thegn_core::thread_name::spawn_named("thegn-paste-err", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        read_capped(stderr, cap)
    });

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Ok(None) => {
                timed_out = true;
                if let Err(error) = child.kill() {
                    tracing::debug!(target: "thegn::paste", %error, "remote drop timeout kill failed");
                }
                break child.wait().map_err(|error| format!("ssh wait: {error}"));
            }
            Err(error) => {
                if let Err(kill_error) = child.kill() {
                    tracing::debug!(target: "thegn::paste", %kill_error, "remote drop child kill after wait error failed");
                }
                if let Err(wait_error) = child.wait() {
                    tracing::debug!(target: "thegn::paste", %wait_error, "remote drop child wait after wait error failed");
                }
                break Err(format!("ssh wait: {error}"));
            }
        }
    };

    if writer.join().is_err() {
        tracing::debug!(target: "thegn::paste", "remote drop input worker panicked");
    }
    let stdout = match stdout_reader.join() {
        Ok(output) => output,
        Err(_) => {
            tracing::debug!(target: "thegn::paste", "remote drop stdout worker panicked");
            String::new()
        }
    };
    let stderr = match stderr_reader.join() {
        Ok(output) => output,
        Err(_) => {
            tracing::debug!(target: "thegn::paste", "remote drop stderr worker panicked");
            String::new()
        }
    };

    let status = status?;
    Ok(DriveOutcome {
        success: status.success(),
        timed_out,
        stdout,
        stderr,
    })
}

/// Stream the image over the worktree's existing control channel into the
/// confined remote drop dir, and return the **remote** absolute path (printed by
/// the remote script so `$HOME` is resolved without a second round-trip).
fn remote_drop(
    loc: &GitLoc,
    cfg: &ClipboardConfig,
    name: &str,
    bytes: &[u8],
) -> Result<String, String> {
    let script = paste_drop::remote_drop_script(&cfg.remote_dir, name, cfg.keep_hours);
    let cmd = loc.sh_command(&script);
    let outcome = drive_child(cmd, bytes, REMOTE_DROP_TIMEOUT, REMOTE_DROP_OUTPUT_CAP)?;
    if outcome.timed_out {
        return Err(format!(
            "remote drop timed out after {}s; the image was not delivered",
            REMOTE_DROP_TIMEOUT.as_secs()
        ));
    }
    if !outcome.success {
        let detail = outcome.stderr.trim();
        let detail = if detail.is_empty() {
            "remote command failed"
        } else {
            detail
        };
        return Err(detail.to_string());
    }
    let path = outcome.stdout.trim();
    if path.is_empty() {
        return Err("remote drop produced no path".to_string());
    }
    Ok(path.to_string())
}

/// Delete local drop files older than `keep_hours`, confined to the drop dir
/// (regular files matching the `img-*.png` stem only). Best-effort — a sweep
/// failure must never fail the paste.
fn sweep_local(dir: &Path, keep_hours: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        // Only files this feature wrote — never a stray user file.
        if !(name.starts_with("img-") && name.ends_with(".png")) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let age_secs = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if paste_drop::sweep_eligible(age_secs, keep_hours) {
            let _ = std::fs::remove_file(&path); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        }
    }
}

/// Turn an outcome into the loop's pending action: an optional (pane, path) to
/// paste, plus a status message (empty ⇒ no message). Pure so the mapping —
/// including the exact user-facing strings — is unit-tested without a pane.
pub(crate) fn resolve(outcome: PasteImageOutcome) -> (Option<(u32, String)>, String) {
    match outcome {
        PasteImageOutcome::Pasted {
            pane,
            path,
            remote,
            bytes,
        } => {
            let where_ = if remote { "remote" } else { "local" };
            let msg = format!(
                "Pasted image ({}, {where_})",
                paste_drop::human_bytes(bytes as u64)
            );
            (Some((pane, path)), msg)
        }
        PasteImageOutcome::NoImage => (
            None,
            "No PNG image available (clipboard reader unavailable or clipboard empty; macOS: pngpaste; Linux: wl-paste or xclip; Windows: PowerShell)".to_string(),
        ),
        PasteImageOutcome::ReadTimedOut => (
            None,
            "Clipboard image read timed out".to_string(),
        ),
        PasteImageOutcome::TooLarge {
            bytes: Some(bytes),
            cap,
        } => (
            None,
            format!(
                "Clipboard image {} exceeds the {} cap ([clipboard] max_image_bytes)",
                paste_drop::human_bytes(bytes),
                paste_drop::human_bytes(cap)
            ),
        ),
        PasteImageOutcome::TooLarge { bytes: None, cap } => (
            None,
            format!(
                "Clipboard image exceeds the {} cap ([clipboard] max_image_bytes)",
                paste_drop::human_bytes(cap)
            ),
        ),
        PasteImageOutcome::Failed { reason } => (None, format!("Image paste failed: {reason}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_child_returns_stdout_and_status_with_a_payload_larger_than_the_pipe() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "cat >/dev/null; echo /remote/img.png"]);

        let payload = vec![7_u8; 300_000];
        let outcome = drive_child(cmd, &payload, std::time::Duration::from_secs(20), 4096)
            .expect("child completes");

        assert!(outcome.success);
        assert!(!outcome.timed_out);
        assert_eq!(outcome.stdout.trim(), "/remote/img.png");
    }

    #[test]
    fn drive_child_caps_a_chatty_child_without_blocking_it() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", r#"head -c 200000 /dev/zero | tr "\0" a"#]);

        let outcome = drive_child(cmd, &[], std::time::Duration::from_secs(20), 16)
            .expect("chatty child completes");

        assert!(
            outcome.success,
            "the capped reader must drain excess output"
        );
        assert!(!outcome.timed_out);
        assert_eq!(outcome.stdout.len(), 16);
    }

    #[test]
    fn drive_child_kills_a_hung_child_at_the_deadline() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "exec sleep 30"]);
        let started = std::time::Instant::now();

        let outcome = drive_child(cmd, &[], std::time::Duration::from_millis(300), 4096)
            .expect("timed-out child is reaped");
        let elapsed = started.elapsed();

        assert!(outcome.timed_out);
        assert!(!outcome.success);
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "deadline should stop the child promptly, elapsed: {elapsed:?}"
        );
    }

    #[test]
    fn drive_child_reports_a_failing_exit_and_its_stderr() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "echo boom >&2; exit 3"]);

        let outcome = drive_child(cmd, &[], std::time::Duration::from_secs(20), 4096)
            .expect("child status is returned");

        assert!(!outcome.success);
        assert!(!outcome.timed_out);
        assert_eq!(outcome.stderr.trim(), "boom");
    }

    #[test]
    fn drop_refuses_when_the_location_is_unreadable() {
        let state = crate::testenv::IsolatedState::with_runtime_dir();
        std::fs::create_dir_all(state.state_home().join("thegn/thegn.db")).unwrap();

        let wt = tempfile::tempdir().unwrap();
        let bytes = valid_png();
        let result = drop_bytes(
            wt.path(),
            &ClipboardConfig::default(),
            "img-test-aa.png",
            &bytes,
        );

        assert!(matches!(result, Err(ref message) if message.contains("paste refused")));
        assert!(!local_drop_dir().join("img-test-aa.png").exists());
    }

    #[test]
    fn drop_rejects_invalid_png_before_resolving_or_writing() {
        let wt = tempfile::tempdir().unwrap();
        let result = drop_bytes(
            wt.path(),
            &ClipboardConfig::default(),
            "img-test-invalid.png",
            b"not a png",
        );

        // Bytes with no PNG signature are refused as a non-PNG; a PNG-signed
        // but undecodable body is refused as an invalid PNG.
        assert!(
            matches!(result, Err(ref message) if message.contains("clipboard image is not a PNG"))
        );
        let truncated = drop_bytes(
            wt.path(),
            &ClipboardConfig::default(),
            "img-test-invalid.png",
            b"\x89PNG\r\n\x1a\n",
        );
        assert!(
            matches!(truncated, Err(ref message) if message.contains("clipboard PNG is invalid"))
        );
        assert_eq!(std::fs::read_dir(wt.path()).unwrap().count(), 0);
        assert!(!local_drop_dir().join("img-test-invalid.png").exists());
    }

    #[test]
    fn drop_writes_locally_for_a_readable_local_worktree() {
        let _state = crate::testenv::IsolatedState::with_runtime_dir();
        let _db = thegn_core::db::Db::open().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let bytes = valid_png();

        let result = drop_bytes(
            wt.path(),
            &ClipboardConfig::default(),
            "img-test-aa.png",
            &bytes,
        );

        let (path, remote) = result.unwrap();
        assert!(!remote);
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn rand_token_is_alnum_and_right_length() {
        let t = rand_token(6);
        assert_eq!(t.len(), 6);
        assert!(
            t.chars()
                .all(|c| c.is_ascii_alphanumeric() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    fn resolve_pasted_carries_pane_and_path() {
        let (paste, msg) = resolve(PasteImageOutcome::Pasted {
            pane: 7,
            path: "/d/img.png".into(),
            remote: true,
            bytes: 2048,
        });
        assert_eq!(paste, Some((7, "/d/img.png".to_string())));
        assert!(msg.contains("remote") && msg.contains("2 KiB"));
    }

    #[test]
    fn resolve_failures_paste_nothing_and_name_the_cause() {
        let (p, msg) = resolve(PasteImageOutcome::NoImage);
        assert!(p.is_none());
        assert!(
            msg.contains("clipboard reader unavailable") && msg.contains("Windows: PowerShell")
        );

        let (p, msg) = resolve(PasteImageOutcome::ReadTimedOut);
        assert!(p.is_none());
        assert_eq!(msg, "Clipboard image read timed out");

        let (p, msg) = resolve(PasteImageOutcome::TooLarge {
            bytes: Some(11 * 1024 * 1024),
            cap: 10 * 1024 * 1024,
        });
        assert!(p.is_none(), "over-limit pastes nothing");
        assert!(msg.contains("11.0 MiB") && msg.contains("10.0 MiB"));

        // A read stopped at the cap does not invent a size.
        let (p, msg) = resolve(PasteImageOutcome::TooLarge {
            bytes: None,
            cap: 10 * 1024 * 1024,
        });
        assert!(p.is_none());
        assert_eq!(
            msg,
            "Clipboard image exceeds the 10.0 MiB cap ([clipboard] max_image_bytes)"
        );

        let (p, msg) = resolve(PasteImageOutcome::Failed {
            reason: "host unreachable".into(),
        });
        assert!(p.is_none());
        assert!(msg.contains("host unreachable"));
    }

    #[test]
    fn signature_only_png_is_rejected_before_drop() {
        let reason = validate_png(b"\x89PNG\r\n\x1a\n").unwrap_err();
        let (paste, msg) = resolve(PasteImageOutcome::Failed { reason });
        assert!(paste.is_none());
        assert!(msg.contains("clipboard PNG is invalid"));
        assert!(validate_png(b"not a png").is_err());
    }

    fn valid_png() -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(1, 1))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn local_drop_writes_0600_in_0700_dir_and_sweeps() {
        let dir = std::env::temp_dir().join(format!(
            "thegn-paste-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller

        let path = write_drop_to_dir(&dir, 24, "img-1-aa.png", b"\x89PNG-fake").expect("drop ok");
        let p = Path::new(&path);
        assert!(p.exists());
        assert_eq!(std::fs::read(p).unwrap(), b"\x89PNG-fake");
        // Read back through the fsperm seam so this stays platform-free (`None`
        // where mode bits don't exist; there the DACL is the restriction).
        if let Some(mode) = thegn_core::fsperm::mode_bits(p).unwrap() {
            assert_eq!(mode, 0o600, "file is 0600");
        }
        if let Some(mode) = thegn_core::fsperm::mode_bits(&dir).unwrap() {
            assert_eq!(mode, 0o700, "dir is 0700");
        }

        // A same-name leftover is replaced rather than failing the paste — the
        // e2e-frozen name repeats, and `create_new` would otherwise error.
        let again = write_drop_to_dir(&dir, 24, "img-1-aa.png", b"second").expect("re-drop ok");
        assert_eq!(std::fs::read(&again).unwrap(), b"second");

        // A stale drop is swept; a fresh one and a stray file survive.
        let stale = dir.join("img-old-bb.png");
        std::fs::write(&stale, b"x").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let stray = dir.join("keep.txt");
        std::fs::write(&stray, b"y").unwrap();
        sweep_local(&dir, 24);
        assert!(!stale.exists(), "stale img-*.png swept");
        assert!(stray.exists(), "non-drop file untouched");
        assert!(p.exists(), "fresh drop kept");

        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }
}
