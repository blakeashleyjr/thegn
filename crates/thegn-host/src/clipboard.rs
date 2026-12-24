//! Bounded asynchronous system-clipboard writes via the platform CLI tool
//! (`wl-copy` / `xclip` / `xsel` / `pbcopy` / `clip`). This complements the
//! OSC52 escape the host also emits on copy: OSC52 carries the selection to
//! the *outer* terminal (and works over SSH), while these tools hit the local
//! clipboard directly — covering terminals and desktops that don't honor
//! OSC52 (the common reason "it didn't actually copy"). The candidate
//! selection is pure and unit-tested. A single latest-wins worker owns helper
//! lifetimes and cancellation so a hung tool cannot accumulate resources.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Refuse rather than truncate: clipboard text can contain passwords and a
/// partial paste is more dangerous than an explicit failure.
pub const MAX_PAYLOAD_BYTES: usize = 1024 * 1024;
/// Per-helper budget for process startup and closing stdin after the payload.
const HELPER_START_WRITE_BUDGET: Duration = Duration::from_secs(2);
/// Per-helper budget from spawn through observed exit.
const HELPER_EXIT_BUDGET: Duration = Duration::from_secs(5);
/// Whole-copy ceiling across all fallback candidates.
const OPERATION_BUDGET: Duration = Duration::from_secs(10);
const PASTE_OPERATION_BUDGET: Duration = Duration::from_secs(2);
/// Whole image-read ceiling across all candidates.
const IMAGE_READ_OPERATION_BUDGET: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOutcome {
    Succeeded,
    Failed,
}

/// What the system-clipboard helper reported, as the copy summary sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperResult {
    Succeeded,
    Failed,
    /// The helper failed, but this host has no display for it to reach (an ssh
    /// session): the failure is expected and is not shown.
    NoDisplay,
}

impl HelperResult {
    /// Map the worker outcome, treating a failure without a display as expected.
    pub fn from_outcome(outcome: CopyOutcome, display_available: bool) -> Self {
        match (outcome, display_available) {
            (CopyOutcome::Succeeded, _) => Self::Succeeded,
            (CopyOutcome::Failed, true) => Self::Failed,
            (CopyOutcome::Failed, false) => Self::NoDisplay,
        }
    }
}

/// Whether a local helper can reach a display: always off Linux, else a
/// Wayland or X11 display variable must be set.
pub fn display_available() -> bool {
    !cfg!(target_os = "linux")
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var_os("DISPLAY").is_some()
}

/// The single final copy toast, combining OSC 52 admission and the helper result.
pub fn copy_summary(osc52: bool, helper: HelperResult, chars: usize) -> String {
    match (osc52, helper) {
        (true, HelperResult::Succeeded) => {
            format!("Copied {chars} chars (terminal + system clipboard)")
        }
        (true, HelperResult::NoDisplay) => format!("Copied {chars} chars (terminal)"),
        (true, HelperResult::Failed) => {
            format!("Copied {chars} chars (terminal); system clipboard helper failed")
        }
        (false, HelperResult::Succeeded) => format!("Copied {chars} chars (system clipboard)"),
        (false, HelperResult::Failed | HelperResult::NoDisplay) => {
            "Copy failed: terminal copy refused and no clipboard helper completed".into()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyError {
    NotStarted,
    PayloadTooLarge { bytes: usize },
}

impl std::fmt::Display for CopyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotStarted => f.write_str("clipboard worker is unavailable"),
            Self::PayloadTooLarge { bytes } => write!(
                f,
                "clipboard text is {bytes} bytes; the maximum is {MAX_PAYLOAD_BYTES} bytes"
            ),
        }
    }
}

struct CopyJob {
    payload: Arc<[u8]>,
    /// Also store the payload as the PRIMARY selection (middle-click paste).
    primary: bool,
    cancelled: Arc<AtomicBool>,
}

struct WorkerState {
    pending: Option<CopyJob>,
    current: Option<Arc<AtomicBool>>,
    shutdown: bool,
}

struct ClipboardInner {
    state: Mutex<WorkerState>,
    wake: Condvar,
    outcome: Mutex<Option<CopyOutcome>>,
    waker: termwiz::terminal::TerminalWaker,
}

pub struct Clipboard {
    inner: Arc<ClipboardInner>,
    worker: Option<JoinHandle<()>>,
}

static ACTIVE: OnceLock<Mutex<Weak<ClipboardInner>>> = OnceLock::new();

fn active_slot() -> &'static Mutex<Weak<ClipboardInner>> {
    ACTIVE.get_or_init(|| Mutex::new(Weak::new()))
}

impl Clipboard {
    pub fn start(waker: termwiz::terminal::TerminalWaker) -> Self {
        let inner = Arc::new(ClipboardInner {
            state: Mutex::new(WorkerState {
                pending: None,
                current: None,
                shutdown: false,
            }),
            wake: Condvar::new(),
            outcome: Mutex::new(None),
            waker,
        });
        *active_slot().lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&inner);
        let worker_inner = Arc::clone(&inner);
        let worker = thegn_core::thread_name::try_spawn_named("thegn-clipboard", move || {
            worker_loop(worker_inner)
        })
        .expect("clipboard worker thread must start");
        Self {
            inner,
            worker: Some(worker),
        }
    }

    pub fn shutdown(&mut self) {
        let should_join = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown {
                false
            } else {
                state.shutdown = true;
                state.pending = None;
                if let Some(cancelled) = &state.current {
                    cancelled.store(true, Ordering::Release);
                }
                self.inner.wake.notify_one();
                true
            }
        };
        if should_join && let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let mut active = active_slot().lock().unwrap_or_else(|e| e.into_inner());
        if active
            .upgrade()
            .is_some_and(|current| Arc::ptr_eq(&current, &self.inner))
        {
            *active = Weak::new();
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Queue the latest clipboard value. Replacing a pending or active value
/// cancels the older helper; cancellation is not reported as a failure.
pub fn copy(text: &str) -> Result<(), CopyError> {
    queue(text, false)
}

/// [`copy`] for text the user selected with the mouse: on platforms that have
/// one, it also becomes the PRIMARY selection, so a middle click pastes it.
/// Only the clipboard write is reported; PRIMARY is best-effort.
pub fn copy_selection(text: &str) -> Result<(), CopyError> {
    queue(text, true)
}

fn queue(text: &str, primary: bool) -> Result<(), CopyError> {
    let bytes = text.as_bytes();
    if bytes.len() > MAX_PAYLOAD_BYTES {
        refuse_oversized(bytes.len());
        return Err(CopyError::PayloadTooLarge { bytes: bytes.len() });
    }
    let Some(inner) = active_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .upgrade()
    else {
        return Err(CopyError::NotStarted);
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    let job = CopyJob {
        payload: Arc::from(bytes),
        primary,
        cancelled,
    };
    let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    if state.shutdown {
        return Err(CopyError::NotStarted);
    }
    supersede(&mut state);
    state.pending = Some(job);
    inner.wake.notify_one();
    Ok(())
}

/// Refuse a latest request known to exceed the cap, cancelling older copies.
pub(crate) fn refuse_oversized(bytes: usize) {
    if bytes <= MAX_PAYLOAD_BYTES {
        return;
    }
    if let Some(inner) = active_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .upgrade()
    {
        // The refused value is still the latest request: an older pending or
        // in-flight copy must not land afterwards and report success.
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        supersede(&mut state);
        record_outcome(&inner, CopyOutcome::Failed);
    }
}

/// Drop the pending copy and cancel the in-flight helper: a newer request
/// (accepted or refused) replaces both.
fn supersede(state: &mut WorkerState) {
    state.pending = None;
    if let Some(cancelled) = &state.current {
        cancelled.store(true, Ordering::Release);
    }
}

/// Drain the latest completed result on the UI loop. Results contain no
/// clipboard text, helper argv, or error output.
pub fn poll_outcome() -> Option<CopyOutcome> {
    let inner = active_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .upgrade()?;
    inner
        .outcome
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

fn record_outcome(inner: &ClipboardInner, outcome: CopyOutcome) {
    *inner.outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
    let _ = inner.waker.wake(); // best-effort: completion must not fail the copy path
}

fn worker_loop(inner: Arc<ClipboardInner>) {
    crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
    loop {
        let job = {
            let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            while state.pending.is_none() && !state.shutdown {
                state = inner.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if state.shutdown {
                return;
            }
            let job = state.pending.take().expect("pending clipboard job");
            state.current = Some(Arc::clone(&job.cancelled));
            job
        };
        let succeeded = run_job(&job, &detect(), Instant::now());
        finish_job(&inner, &job, succeeded);
        if job.primary && begin_primary(&inner, &job) {
            let candidates = candidates_primary(std::env::consts::OS, on_wayland());
            if !run_job(&job, &candidates, Instant::now()) {
                tracing::debug!(target: "thegn::clipboard", "PRIMARY selection was not stored");
            }
            inner
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .current = None;
        }
    }
}

/// Re-arm `job` as the in-flight one for its PRIMARY write, so a newer copy or
/// a shutdown still cancels it. `false` when it was already superseded.
fn begin_primary(inner: &ClipboardInner, job: &CopyJob) -> bool {
    let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    if state.shutdown || state.pending.is_some() || job.cancelled.load(Ordering::Acquire) {
        return false;
    }
    state.current = Some(Arc::clone(&job.cancelled));
    true
}

fn finish_job(inner: &ClipboardInner, job: &CopyJob, succeeded: bool) {
    let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    state.current = None;
    if !job.cancelled.load(Ordering::Acquire) && !state.shutdown {
        record_outcome(
            inner,
            if succeeded {
                CopyOutcome::Succeeded
            } else {
                CopyOutcome::Failed
            },
        );
    }
}

/// Ordered clipboard-tool argv candidates for `(os, wayland)`. Pure — the
/// caller resolves `os`/`wayland` from the environment. The first tool that
/// successfully spawns wins.
pub fn candidates(os: &str, wayland: bool) -> Vec<Vec<&'static str>> {
    match os {
        "macos" => vec![vec!["pbcopy"]],
        "windows" => vec![vec!["clip"]],
        // Linux/BSD: prefer the session's display-server tool, then fall back
        // to the other so a mislabelled session still copies.
        _ if wayland => vec![
            vec!["wl-copy"],
            vec!["xclip", "-selection", "clipboard"],
            vec!["xsel", "--clipboard", "--input"],
        ],
        _ => vec![
            vec!["xclip", "-selection", "clipboard"],
            vec!["xsel", "--clipboard", "--input"],
            vec!["wl-copy"],
        ],
    }
}

/// Ordered argv candidates that store the PRIMARY selection. Pure. Empty where
/// the platform has no such selection.
pub fn candidates_primary(os: &str, wayland: bool) -> Vec<Vec<&'static str>> {
    match os {
        "macos" | "windows" => Vec::new(),
        _ if wayland => vec![
            vec!["wl-copy", "--primary"],
            vec!["xclip", "-selection", "primary"],
            vec!["xsel", "--primary", "--input"],
        ],
        _ => vec![
            vec!["xclip", "-selection", "primary"],
            vec!["xsel", "--primary", "--input"],
            vec!["wl-copy", "--primary"],
        ],
    }
}

fn on_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// The candidate list for the live environment.
fn detect() -> Vec<Vec<&'static str>> {
    candidates(std::env::consts::OS, on_wayland())
}

/// Ordered clipboard-*read* argv candidates for `(os, wayland)` — the paste
/// counterpart of [`candidates`]. Pure; the first tool that produces output wins.
pub fn paste_candidates(os: &str, wayland: bool) -> Vec<Vec<&'static str>> {
    match os {
        "macos" => vec![vec!["pbpaste"]],
        // PowerShell's Get-Clipboard is the closest built-in on Windows.
        "windows" => vec![vec![
            "powershell",
            "-NoProfile",
            "-Command",
            "Get-Clipboard",
        ]],
        _ if wayland => vec![
            vec!["wl-paste", "--no-newline"],
            vec!["xclip", "-selection", "clipboard", "-o"],
            vec!["xsel", "--clipboard", "--output"],
        ],
        _ => vec![
            vec!["xclip", "-selection", "clipboard", "-o"],
            vec!["xsel", "--clipboard", "--output"],
            vec!["wl-paste", "--no-newline"],
        ],
    }
}

/// Ordered argv candidates that read the PRIMARY selection. Pure; the read
/// counterpart of [`candidates_primary`].
pub fn paste_candidates_primary(os: &str, wayland: bool) -> Vec<Vec<&'static str>> {
    match os {
        "macos" | "windows" => Vec::new(),
        _ if wayland => vec![
            vec!["wl-paste", "--primary", "--no-newline"],
            vec!["xclip", "-selection", "primary", "-o"],
            vec!["xsel", "--primary", "--output"],
        ],
        _ => vec![
            vec!["xclip", "-selection", "primary", "-o"],
            vec!["xsel", "--primary", "--output"],
            vec!["wl-paste", "--primary", "--no-newline"],
        ],
    }
}

/// What a middle click pastes: the PRIMARY selection, or the clipboard when
/// PRIMARY is empty or the platform has none. Blocking, like [`paste`].
pub fn paste_primary() -> Option<String> {
    let deadline = Instant::now() + PASTE_OPERATION_BUDGET;
    let candidates = paste_candidates_primary(std::env::consts::OS, on_wayland());
    read_from_candidates(&candidates, deadline).or_else(paste)
}

/// Read the system clipboard, trying each candidate tool until one produces
/// output. Returns `None` when no tool is installed or the clipboard is empty.
/// Synchronous (a short subprocess) — call off the hot path; used for the `"+`
/// register paste, a deliberate user action.
pub fn paste() -> Option<String> {
    let deadline = Instant::now() + PASTE_OPERATION_BUDGET;
    read_from_candidates(
        &paste_candidates(std::env::consts::OS, on_wayland()),
        deadline,
    )
}

/// Ordered clipboard-**image**-read argv candidates for `(os, wayland)`, each of
/// which writes the clipboard image to **stdout as PNG** — the single interchange
/// format for the image-paste drop (THE-24). Pure; the first tool that produces
/// non-empty output wins. A tool that fails when the clipboard holds no image
/// (`wl-paste`/`xclip` exit non-zero for a missing type) simply advances the
/// chain, so no separate "list types" probe is needed — the read's own failure
/// is the signal.
///
/// The `image/png` MIME is requested explicitly so the clipboard tool converts
/// or refuses. The paste worker also performs bounded PNG decoding before it
/// writes or transfers the returned bytes.
pub fn image_read_candidates(os: &str, wayland: bool) -> Vec<Vec<&'static str>> {
    match os {
        // pngpaste writes the clipboard image to stdout as PNG with `-`.
        "macos" => vec![vec!["pngpaste", "-"]],
        // Best-effort: emit the clipboard image as raw PNG bytes on stdout via
        // .NET. Untested on the shipping (Linux) alpha; degrades honestly when
        // absent. Kept as a candidate so a working box gets it for free.
        "windows" => vec![vec![
            "powershell",
            "-NoProfile",
            "-Command",
            "Add-Type -AssemblyName System.Windows.Forms,System.Drawing; \
             $i=[Windows.Forms.Clipboard]::GetImage(); \
             if($i){$m=New-Object IO.MemoryStream; \
             $i.Save($m,[Drawing.Imaging.ImageFormat]::Png); \
             $o=[Console]::OpenStandardOutput(); $b=$m.ToArray(); $o.Write($b,0,$b.Length)}",
        ]],
        // Prefer the session's display-server tool, then fall back to the other
        // so a mislabelled session still reads (mirrors `paste_candidates`).
        _ if wayland => vec![
            vec!["wl-paste", "-t", "image/png"],
            vec!["xclip", "-selection", "clipboard", "-t", "image/png", "-o"],
        ],
        _ => vec![
            vec!["xclip", "-selection", "clipboard", "-t", "image/png", "-o"],
            vec!["wl-paste", "-t", "image/png"],
        ],
    }
}

/// Result of one clipboard image read.
#[derive(Debug, PartialEq, Eq)]
pub enum ImageRead {
    /// The first tool that produced output, at most `max_bytes` long.
    Png(Vec<u8>),
    /// A tool produced more than `max_bytes`; it was killed and nothing more
    /// was read.
    TooLarge,
    /// No tool is installed, the clipboard holds no image, or every tool
    /// failed.
    Missing,
    /// The clipboard helper did not finish within the shared read budget.
    Timeout,
}

/// Read a clipboard **image** as PNG bytes, trying each candidate tool until one
/// produces non-empty output. The read is bounded in both time
/// (a fixed budget across all candidates) and size: a tool
/// that writes more than `max_bytes` is killed and reported as
/// [`ImageRead::TooLarge`] instead of being buffered whole. Off-loop only (an
/// image read plus the subsequent transfer is not acceptable on the event
/// loop) — called from the `paste_image` worker.
pub fn read_image(max_bytes: u64) -> ImageRead {
    let deadline = Instant::now() + IMAGE_READ_OPERATION_BUDGET;
    for argv in image_read_candidates(std::env::consts::OS, on_wayland()) {
        if Instant::now() >= deadline {
            return ImageRead::Timeout;
        }
        match read_image_from(&argv, deadline, max_bytes) {
            ImageRead::Missing => {}
            found => return found,
        }
    }
    ImageRead::Missing
}

/// Spawn one image-read tool and capture its stdout as **raw bytes** (not
/// lossy-UTF-8 like `read_from`, since PNG is binary). `Missing` if it can't
/// spawn, exits non-zero, or yields nothing; `Timeout` if it misses `deadline`.
fn read_image_from(argv: &[&str], deadline: Instant, max_bytes: u64) -> ImageRead {
    match capture_from(argv, deadline, max_bytes) {
        Capture::Bytes(bytes) if !bytes.is_empty() => ImageRead::Png(bytes),
        Capture::TooLarge => ImageRead::TooLarge,
        Capture::Timeout => ImageRead::Timeout,
        Capture::Bytes(_) | Capture::Miss => ImageRead::Missing,
    }
}

/// Spawn one read tool and capture its stdout as a `String`. `None` if it can't
/// spawn, exits non-zero, or yields no output.
fn read_from(argv: &[&str], deadline: Instant) -> Option<String> {
    let Capture::Bytes(bytes) = capture_from(argv, deadline, MAX_PAYLOAD_BYTES as u64) else {
        return None;
    };
    let s = String::from_utf8_lossy(&bytes).into_owned();
    if s.is_empty() { None } else { Some(s) }
}

fn read_from_candidates(candidates: &[Vec<&str>], deadline: Instant) -> Option<String> {
    for argv in candidates {
        if Instant::now() >= deadline {
            return None;
        }
        if let Some(output) = read_from(argv, deadline) {
            return Some(output);
        }
    }
    None
}

enum Capture {
    Bytes(Vec<u8>),
    TooLarge,
    Timeout,
    Miss,
}

/// Run one clipboard read helper in its own process group and capture at most
/// `max_bytes` of stdout before `deadline`. Reads are polled on this thread so
/// cleanup never joins a reader blocked by an escaped descendant.
#[expect(clippy::disallowed_methods)]
fn capture_from(argv: &[&str], deadline: Instant, max_bytes: u64) -> Capture {
    let Some((cmd, args)) = argv.split_first() else {
        return Capture::Miss;
    };
    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok((mut child, group)) = crate::platform::spawn_clipboard_helper(&mut command) else {
        return Capture::Miss;
    };
    let Some(mut stdout) = child.stdout.take() else {
        cleanup_clipboard_child(&mut child, &group);
        return Capture::Miss;
    };
    if crate::platform::gate_pipe_nonblocking(&stdout).is_err() {
        cleanup_clipboard_child(&mut child, &group);
        return Capture::Miss;
    }
    let mut bytes = Vec::new();
    let mut buffer = [0; 8192];
    let mut eof = false;
    let mut child_succeeded = false;
    loop {
        if Instant::now() >= deadline {
            cleanup_clipboard_child(&mut child, &group);
            return Capture::Timeout;
        }
        if !eof {
            let remaining = max_bytes.saturating_sub(bytes.len() as u64);
            let read_len = remaining.saturating_add(1).min(buffer.len() as u64) as usize;
            match crate::platform::gate_pipe_read(&mut stdout, &mut buffer[..read_len]) {
                Ok(0) => eof = true,
                Ok(count) => {
                    bytes.extend_from_slice(&buffer[..count]);
                    if bytes.len() as u64 > max_bytes {
                        cleanup_clipboard_child(&mut child, &group);
                        return Capture::TooLarge;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => {
                    cleanup_clipboard_child(&mut child, &group);
                    return Capture::Miss;
                }
            }
        }
        if !child_succeeded {
            match crate::platform::gate_child_exited(&mut child) {
                Ok(true) => {
                    let Ok(status) = child.wait() else {
                        group.kill();
                        return Capture::Miss;
                    };
                    if !status.success() {
                        // A failed preferred helper may leave a descendant holding
                        // stdout; do not let that delay the next fallback.
                        group.kill();
                        return Capture::Miss;
                    }
                    child_succeeded = true;
                }
                Ok(false) => {}
                Err(_) => {
                    cleanup_clipboard_child(&mut child, &group);
                    return Capture::Miss;
                }
            }
        }
        if child_succeeded && eof {
            return Capture::Bytes(bytes);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Kill owned helper processes and wait only for a short cleanup window.
/// Dropping the pipe releases this thread even if an escaped descendant kept
/// another writer open; dropping `Child` after the bounded poll never blocks.
#[expect(
    clippy::disallowed_methods,
    reason = "wait only reaps a child the bounded poll already saw exit"
)]
fn cleanup_clipboard_child(child: &mut std::process::Child, group: &crate::platform::GroupHandle) {
    group.kill();
    drop(child.kill());
    let cleanup_deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < cleanup_deadline {
        match crate::platform::gate_child_exited(child) {
            Ok(true) => {
                drop(child.wait());
                return;
            }
            Ok(false) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => return,
        }
    }
}

fn run_job(job: &CopyJob, candidates: &[Vec<&str>], started: Instant) -> bool {
    let deadline = started + OPERATION_BUDGET;
    for argv in candidates {
        if job.cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return false;
        }
        if pipe_to(argv, Arc::clone(&job.payload), &job.cancelled, deadline) {
            return true;
        }
    }
    false
}

/// Spawn one helper and write the payload with bounded progress. Returns
/// `true` only if the tool exits successfully. The writer is one short-lived,
/// joined thread for the current helper only; killing the process group closes
/// its pipe and lets that thread settle.
#[expect(clippy::disallowed_methods)]
fn pipe_to(
    argv: &[&str],
    payload: Arc<[u8]>,
    cancelled: &AtomicBool,
    operation_deadline: Instant,
) -> bool {
    let Some((cmd, args)) = argv.split_first() else {
        return false;
    };
    let attempt_started = Instant::now();
    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok((mut child, group)) = crate::platform::spawn_clipboard_helper(&mut command) else {
        return false;
    };
    let spawned = Instant::now();
    let write_deadline = (attempt_started + HELPER_START_WRITE_BUDGET).min(operation_deadline);
    let exit_deadline = (spawned + HELPER_EXIT_BUDGET).min(operation_deadline);
    let Some(stdin) = child.stdin.take() else {
        group.kill();
        drop(child.kill());
        drop(child.wait());
        return false;
    };
    let (write_tx, write_rx) = std::sync::mpsc::sync_channel(1);
    let writer = thegn_core::thread_name::spawn_named("thegn-clip-feed", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        let mut stdin = stdin;
        let result = stdin.write_all(&payload);
        drop(stdin);
        drop(write_tx.send(result));
    });

    let (exit_tx, exit_rx) = std::sync::mpsc::sync_channel(1);
    let waiter = thegn_core::thread_name::spawn_named("thegn-clip-wait", move || {
        drop(exit_tx.send(child.wait()));
    });
    loop {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= write_deadline {
            group.kill();
            drop(write_rx.recv_timeout(Duration::from_millis(50)));
            drop(writer.join());
            drop(exit_rx.recv_timeout(Duration::from_millis(250)));
            drop(waiter.join());
            return false;
        }
        match write_rx.recv_timeout(
            write_deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(25)),
        ) {
            Ok(Ok(())) => break,
            Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                group.kill();
                drop(writer.join());
                drop(exit_rx.recv_timeout(Duration::from_millis(250)));
                drop(waiter.join());
                return false;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    loop {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= exit_deadline {
            group.kill();
            drop(writer.join());
            drop(exit_rx.recv_timeout(Duration::from_millis(250)));
            drop(waiter.join());
            return false;
        }
        match exit_rx.recv_timeout(
            exit_deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(25)),
        ) {
            Ok(Ok(status)) => {
                // Native clipboard tools may fork the process that serves the
                // selection and then exit successfully. Preserve that holder.
                let detached = status.success() && group.detach();
                if !detached {
                    group.kill();
                }
                drop(writer.join());
                drop(waiter.join());
                return detached;
            }
            Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                group.kill();
                drop(writer.join());
                drop(waiter.join());
                return false;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_summary_table() {
        use HelperResult::{Failed, NoDisplay, Succeeded};
        let cases = [
            (
                true,
                Succeeded,
                "Copied 5 chars (terminal + system clipboard)",
            ),
            (true, NoDisplay, "Copied 5 chars (terminal)"),
            (
                true,
                Failed,
                "Copied 5 chars (terminal); system clipboard helper failed",
            ),
            (false, Succeeded, "Copied 5 chars (system clipboard)"),
            (
                false,
                Failed,
                "Copy failed: terminal copy refused and no clipboard helper completed",
            ),
            (
                false,
                NoDisplay,
                "Copy failed: terminal copy refused and no clipboard helper completed",
            ),
        ];
        for (osc52, helper, want) in cases {
            assert_eq!(copy_summary(osc52, helper, 5), want);
        }
        assert_eq!(
            HelperResult::from_outcome(CopyOutcome::Failed, false),
            NoDisplay
        );
        assert_eq!(
            HelperResult::from_outcome(CopyOutcome::Failed, true),
            Failed
        );
    }

    #[test]
    fn macos_uses_pbcopy() {
        assert_eq!(candidates("macos", false), vec![vec!["pbcopy"]]);
        assert_eq!(candidates("macos", true), vec![vec!["pbcopy"]]);
    }

    #[test]
    fn windows_uses_clip() {
        assert_eq!(candidates("windows", false), vec![vec!["clip"]]);
    }

    #[test]
    fn wayland_prefers_wl_copy_then_x_tools() {
        let c = candidates("linux", true);
        assert_eq!(c[0], vec!["wl-copy"]);
        assert_eq!(c[1], vec!["xclip", "-selection", "clipboard"]);
        assert!(c.iter().any(|a| a[0] == "xsel"));
    }

    #[test]
    fn x11_prefers_xclip_then_falls_back_to_wl_copy() {
        let c = candidates("linux", false);
        assert_eq!(c[0], vec!["xclip", "-selection", "clipboard"]);
        assert_eq!(c.last().unwrap(), &vec!["wl-copy"]);
    }

    #[test]
    #[cfg(unix)]
    fn pipe_to_returns_false_on_nonzero_exit() {
        // A tool that spawns fine but exits non-zero (like `xclip` failing to
        // reach the display server) must NOT count as success, or it would
        // break the fallback chain. `/bin/false` models that; `/bin/true`
        // models a tool that actually stored the selection.
        let cancelled = AtomicBool::new(false);
        assert!(!pipe_to(
            &["false"],
            Arc::from(&b"x"[..]),
            &cancelled,
            Instant::now() + OPERATION_BUDGET,
        ));
        // `cat` drains the payload before exiting 0; `true` can exit before the
        // write lands, and that EPIPE would make this success case flaky.
        assert!(pipe_to(
            &["sh", "-c", "cat >/dev/null"],
            Arc::from(&b"x"[..]),
            &cancelled,
            Instant::now() + OPERATION_BUDGET,
        ));
        assert!(
            !pipe_to(
                &["definitely-not-a-real-binary-xyz"],
                Arc::from(&b"x"[..]),
                &cancelled,
                Instant::now() + OPERATION_BUDGET,
            ),
            "unspawnable tool is a failure"
        );
    }

    #[test]
    #[cfg(unix)]
    fn stalled_clipboard_read_helper_is_killed_at_its_deadline() {
        let started = Instant::now();
        assert!(
            read_from(
                &["sh", "-c", "sleep 30"],
                Instant::now() + Duration::from_secs(2),
            )
            .is_none()
        );
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    #[cfg(unix)]
    fn stalled_clipboard_copy_helper_is_killed_at_its_operation_deadline() {
        let cancelled = AtomicBool::new(false);
        let started = Instant::now();
        assert!(!pipe_to(
            &["sh", "-c", "cat >/dev/null; sleep 30"],
            Arc::from(&b"payload"[..]),
            &cancelled,
            started + Duration::from_millis(100),
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    #[cfg(unix)]
    fn successful_helper_keeps_its_background_clipboard_holder_alive() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("holder.pid");
        let helper = dir.path().join("fake-copy");
        std::fs::write(
            &helper,
            "#!/bin/sh\ncat >/dev/null\nsleep 30 &\necho $$ > \"$1\"\n",
        )
        .unwrap();
        crate::platform::set_owner_executable(&helper).unwrap();
        let cancelled = AtomicBool::new(false);

        assert!(pipe_to(
            &[helper.to_str().unwrap(), marker.to_str().unwrap()],
            Arc::from(&b"selection"[..]),
            &cancelled,
            Instant::now() + OPERATION_BUDGET,
        ));
        let pid: i32 = std::fs::read_to_string(marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let group = crate::platform::GroupHandle::from_pid(pid);
        let alive = !group.is_empty();
        group.kill();
        assert!(alive, "successful helper's holder was killed");
    }

    #[test]
    #[cfg(unix)]
    fn timed_out_helper_kills_its_background_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("holder.pid");
        let helper = dir.path().join("fake-copy");
        std::fs::write(
            &helper,
            "#!/bin/sh\necho $$ > \"$1\"\ncat >/dev/null\nsleep 30 &\nwait\n",
        )
        .unwrap();
        crate::platform::set_owner_executable(&helper).unwrap();
        let cancelled = AtomicBool::new(false);

        assert!(!pipe_to(
            &[helper.to_str().unwrap(), marker.to_str().unwrap()],
            Arc::from(&b"selection"[..]),
            &cancelled,
            Instant::now() + Duration::from_secs(2),
        ));
        let pid: i32 = std::fs::read_to_string(marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let group = crate::platform::GroupHandle::from_pid(pid);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !group.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let empty = group.is_empty();
        if !empty {
            group.kill();
        }
        assert!(empty, "timeout left the holder process group alive");
    }

    #[test]
    fn oversized_payload_is_refused_without_truncation() {
        let error = CopyError::PayloadTooLarge {
            bytes: MAX_PAYLOAD_BYTES + 1,
        };
        assert_eq!(error, CopyError::PayloadTooLarge { bytes: 1_048_577 });
        assert!(error.to_string().contains("1048577"));
        assert!(error.to_string().contains("1048576"));
    }

    #[test]
    #[cfg(unix)]
    fn unread_stdin_is_cancelled_without_waiting_for_helper_exit() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_later = Arc::clone(&cancelled);
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            cancel_later.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let result = pipe_to(
            &["sh", "-c", "sleep 30"],
            Arc::from(vec![b'x'; MAX_PAYLOAD_BYTES]),
            &cancelled,
            started + OPERATION_BUDGET,
        );
        let _ = timer.join();
        assert!(!result);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn paste_candidates_mirror_copy_tools() {
        assert_eq!(paste_candidates("macos", false), vec![vec!["pbpaste"]]);
        let c = paste_candidates("linux", true);
        assert_eq!(c[0], vec!["wl-paste", "--no-newline"]);
        assert!(c.iter().any(|a| a[0] == "xclip" && a.contains(&"-o")));
        let x = paste_candidates("linux", false);
        assert_eq!(x[0], vec!["xclip", "-selection", "clipboard", "-o"]);
    }

    #[test]
    fn candidates_primary_name_the_primary_selection() {
        let wayland = candidates_primary("linux", true);
        assert_eq!(wayland[0], vec!["wl-copy", "--primary"]);
        let x11 = candidates_primary("linux", false);
        assert_eq!(x11[0], vec!["xclip", "-selection", "primary"]);
        assert_eq!(
            paste_candidates_primary("linux", true)[0],
            vec!["wl-paste", "--primary", "--no-newline"]
        );
        assert_eq!(
            paste_candidates_primary("linux", false)[0],
            vec!["xclip", "-selection", "primary", "-o"]
        );
        for wayland in [true, false] {
            // Every fallback names PRIMARY: a plain one would read or
            // overwrite the clipboard instead.
            for argv in candidates_primary("linux", wayland)
                .iter()
                .chain(&paste_candidates_primary("linux", wayland))
            {
                assert!(
                    argv.iter().any(|arg| arg.trim_matches('-') == "primary"),
                    "{argv:?}"
                );
            }
            for os in ["macos", "windows"] {
                assert!(candidates_primary(os, wayland).is_empty());
                assert!(paste_candidates_primary(os, wayland).is_empty());
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_superseded_copy_does_not_start_its_primary_write() {
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let mut clipboard = Clipboard::start(waker);
        let job = CopyJob {
            payload: Arc::from(&b"selected"[..]),
            primary: true,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        assert!(begin_primary(&clipboard.inner, &job));
        // A newer copy cancels the PRIMARY write that is now in flight.
        supersede(&mut clipboard.inner.state.lock().unwrap());
        assert!(job.cancelled.load(Ordering::Acquire));
        assert!(!begin_primary(&clipboard.inner, &job));
        clipboard.shutdown();
    }

    #[test]
    fn image_read_candidates_request_png_per_platform() {
        assert_eq!(
            image_read_candidates("macos", false),
            vec![vec!["pngpaste", "-"]]
        );
        // Wayland prefers wl-paste with the image/png target, then xclip.
        let w = image_read_candidates("linux", true);
        assert_eq!(w[0], vec!["wl-paste", "-t", "image/png"]);
        assert!(w[1].contains(&"image/png") && w[1][0] == "xclip");
        // X11 prefers xclip, then wl-paste.
        let x = image_read_candidates("linux", false);
        assert_eq!(
            x[0],
            vec!["xclip", "-selection", "clipboard", "-t", "image/png", "-o"]
        );
        assert_eq!(x.last().unwrap()[0], "wl-paste");
        // Every candidate names the PNG interchange type (the drop's format).
        for os in ["linux", "macos"] {
            for cand in image_read_candidates(os, false) {
                assert!(
                    cand.iter().any(|a| a.contains("png")),
                    "{os} candidate {cand:?} must request PNG"
                );
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn read_image_from_captures_raw_stdout_and_rejects_failures() {
        let deadline = || Instant::now() + OPERATION_BUDGET;
        // A tool that emits bytes and exits zero yields those exact bytes …
        assert_eq!(
            read_image_from(&["printf", "\\211PNG"], deadline(), 1024),
            ImageRead::Png(b"\x89PNG".to_vec())
        );
        // … a non-zero exit is skipped …
        assert_eq!(
            read_image_from(&["false"], deadline(), 1024),
            ImageRead::Missing
        );
        // … empty output is treated as "no image" …
        assert_eq!(
            read_image_from(&["true"], deadline(), 1024),
            ImageRead::Missing
        );
        // … and an unspawnable tool is a miss, not a panic.
        assert_eq!(
            read_image_from(&["definitely-not-a-real-binary-xyz"], deadline(), 1024),
            ImageRead::Missing
        );
    }

    #[test]
    #[cfg(unix)]
    fn stalled_clipboard_image_helper_is_killed_at_its_deadline() {
        let started = Instant::now();
        assert_eq!(
            read_image_from(
                &["sh", "-c", "sleep 30"],
                started + Duration::from_millis(500),
                1024,
            ),
            ImageRead::Timeout
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    #[cfg(unix)]
    fn oversized_clipboard_image_is_refused_without_buffering_it_whole() {
        let started = Instant::now();
        // An endless producer: an unbounded reader never returns.
        assert_eq!(
            read_image_from(
                &["sh", "-c", "exec cat /dev/zero"],
                started + Duration::from_secs(5),
                4096,
            ),
            ImageRead::TooLarge
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        // Exactly at the cap is still accepted.
        assert_eq!(
            read_image_from(
                &["sh", "-c", "head -c 4096 /dev/zero"],
                started + OPERATION_BUDGET,
                4096
            ),
            ImageRead::Png(vec![0; 4096])
        );
    }

    #[test]
    #[cfg(unix)]
    fn refused_oversized_copy_cancels_the_in_flight_copy() {
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let mut clipboard = Clipboard::start(waker);
        // Model an older copy whose helper is still running.
        let in_flight = Arc::new(AtomicBool::new(false));
        clipboard.inner.state.lock().unwrap().current = Some(Arc::clone(&in_flight));
        let old_job = CopyJob {
            payload: Arc::from(&b"older copy"[..]),
            primary: false,
            cancelled: Arc::clone(&in_flight),
        };

        refuse_oversized(MAX_PAYLOAD_BYTES + 1);

        assert!(
            in_flight.load(Ordering::Acquire),
            "an older copy must not land after a newer copy was refused"
        );
        // Model the old helper succeeding after the refusal has published.
        // Completion must recheck cancellation while holding the supersession lock.
        finish_job(&clipboard.inner, &old_job, true);
        assert_eq!(poll_outcome(), Some(CopyOutcome::Failed));
        clipboard.shutdown();
    }

    #[test]
    #[cfg(unix)]
    fn failed_read_helper_advances_while_its_descendant_holds_stdout() {
        let candidates = vec![
            vec!["sh", "-c", "sleep 30 & exit 7"],
            vec!["printf", "fallback"],
        ];
        assert_eq!(
            read_from_candidates(&candidates, Instant::now() + Duration::from_secs(2)),
            Some("fallback".to_string())
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn clipboard_read_deadline_returns_even_when_escaped_descendant_holds_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("descendant.pid");
        let script = format!(
            "setsid sh -c 'exec sleep 30' & echo $! > {}; exit 0",
            marker.display()
        );
        let started = Instant::now();
        assert_eq!(
            read_image_from(
                &["sh", "-c", &script],
                started + Duration::from_millis(150),
                1024,
            ),
            ImageRead::Timeout
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        if let Ok(pid) = std::fs::read_to_string(&marker)
            && let Ok(pid) = pid.trim().parse::<i32>()
        {
            crate::platform::GroupHandle::from_pid(pid).kill();
        }
    }
}
