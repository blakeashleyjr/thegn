//! Diagnostics: a `tracing` subscriber with a compact, branded, human-readable
//! formatter and an optional rotating file sink.
//!
//! The stderr sink mirrors the historic `✦ thegn` look (coloured on a TTY).
//! The file sink (opt-in via `[log] file`) is plain + timestamped and rotates by
//! size with a hand-rolled writer (no `tracing-appender` — it only rotates by
//! time). `THEGN_LOG` is an env-filter directive string (e.g.
//! `debug,thegn::db=trace`) that overrides the configured default level.
//!
//! `msg::{info,warn,error}` route here once [`install`] has run (see
//! [`ready`]);
//! before that — and for `msg::die` — they print straight to stderr so early
//! config diagnostics are never lost.
// The file-open-failure fallback writes to stderr directly (logging isn't up).
#![allow(clippy::disallowed_macros)]

use crate::config::{LogConfig, LogFormat, LogLevel};
use crate::diagnostics;
use crate::theme;
use std::cell::RefCell;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

static READY: AtomicBool = AtomicBool::new(false);
static NEXT_FILE_SINK_MARKER: AtomicU64 = AtomicU64::new(1);

/// Whether [`install`] has installed the subscriber. `msg` consults this so its
/// functions fall back to direct stderr before logging is up.
pub fn ready() -> bool {
    READY.load(Ordering::SeqCst)
}

thread_local! {
    /// The worktree tag for the current thread — a bounded opaque tag attached to every
    /// log line the thread emits while a [`WtGuard`] is in scope. The `fmt`
    /// subscriber formats an event on the thread that emitted it, so a
    /// thread-local set for the duration of a worktree-scoped `spawn_blocking`
    /// closure reliably tags all of that closure's logs. Empty ⇒ host-global.
    static CURRENT_WT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// RAII guard that tags the current thread's log lines with a worktree tag and
/// restores the previous tag (usually `None`) on drop. Attach it at the top of a
/// worktree-scoped unit of work (provisioning, pane spawn, a per-worktree
/// refresh) so its diagnostics are attributable — the Logs panel then filters to
/// the active worktree by default. See [`enter_wt`].
#[must_use = "the worktree log tag is cleared as soon as the guard is dropped"]
pub struct WtGuard(Option<String>);

/// Tag this thread's log lines with a worktree tag until the returned guard is
/// dropped. Use [`wt_slug`] to derive a stable tag from a worktree path so both
/// the emitter and the Logs-panel filter agree on the key.
pub fn enter_wt(slug: impl Into<String>) -> WtGuard {
    let slug = slug.into();
    let prev = CURRENT_WT.with(|c| c.replace(if slug.is_empty() { None } else { Some(slug) }));
    WtGuard(prev)
}

impl Drop for WtGuard {
    fn drop(&mut self) {
        let prev = self.0.take();
        CURRENT_WT.with(|c| *c.borrow_mut() = prev);
    }
}

/// The current thread's worktree tag, if any.
fn current_wt() -> Option<String> {
    CURRENT_WT.with(|c| c.borrow().clone())
}

/// A bounded worktree tag derived from normalized native path bytes. The slug is
/// for display only; the versioned digest binds the tag to the complete path. If
/// those bytes cannot be encoded within the identity bound, the `unbound` suffix
/// marks the ambiguous fallback. Empty path ⇒ `""` (host-global).
pub fn wt_slug(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        return String::new();
    }
    // Resolve existing filesystem aliases before deriving the tag. In
    // particular, a checkout opened through a symlink must share the same log
    // scope as its registered path. Keep the lexical spelling as a bounded
    // fallback for paths that are not currently resolvable (for example, a
    // removed checkout mentioned by a diagnostic).
    let identity_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let label = identity_path
        .file_name()
        .map(|name| crate::util::slugify(&name.to_string_lossy()))
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| "worktree".to_string());
    let label: String = label.chars().take(32).collect();
    let max_path_bytes = crate::identity::MAX_IDENTITY_BYTES - 64;
    let normalized_path: PathBuf = identity_path.components().collect();
    match crate::util::native_path_bytes_bounded(&normalized_path, max_path_bytes).and_then(
        |bytes| {
            crate::identity::digest_parts(
                b"thegn/log-worktree",
                &[crate::identity::BytePart::new(&bytes)],
            )
            .map_err(|_| crate::util::NativePathError::TooLong)
        },
    ) {
        Ok(digest) => format!("{label}.{}", crate::identity::hex_bytes(&digest)),
        Err(_) => format!("{label}.unbound"),
    }
}

/// Is `size_bytes` over a `cap_mb`-MiB cap? (`cap_mb == 0` disables the cap.)
pub fn over_cap(size_bytes: u64, cap_mb: u64) -> bool {
    cap_mb > 0 && size_bytes > cap_mb.saturating_mul(1024 * 1024)
}

/// Rotate `path` aside (`path` → `path.1`, replacing any prior `.1`) at startup
/// if it exceeds `cap_mb` MiB. Best-effort and one-generation — used to bound
/// the otherwise-uncapped `thegn-stderr.log` and `audit.log` across restarts.
pub fn rotate_if_over(path: &Path, cap_mb: u64) {
    if cap_mb == 0 {
        return;
    }
    let cap_bytes = cap_mb.saturating_mul(1024 * 1024);
    let _ = crate::fsperm::rotate_log_if_over(path, cap_bytes); // advisory: failures keep appending
}

pub fn audit(event: &str) {
    let dir = crate::util::thegn_dir();
    audit_to_dir(&dir, event);
}

fn audit_to_dir(dir: &Path, event: &str) {
    let _ = std::fs::create_dir_all(dir);
    if let Ok(mut file) = crate::fsperm::open_log_append(&dir.join("audit.log")) {
        use std::io::Write;
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let event = crate::log_redact::redact_text(event);
        let _ = writeln!(file, "[{now}] {event}"); // best-effort: sink write: logging must never panic on its own I/O
    }
}

/// Initialize tracing. Fails silently if called twice (e.g., e2e tests).
/// The plain daemon (whose stdout/stderr are nulled) skips the pointless stderr
/// layer; `thegn serve` runs the same daemon in the foreground and gets one when
/// its stderr is not a terminal.
pub enum Role {
    Cli,
    Watch {
        session: String,
    },
    /// The native compositor: file sink only — stderr would write into the
    /// alternate screen and corrupt the frame.
    Host,
    /// The pane daemon: its OWN file (`thegn-daemon.log`), so the compositor and
    /// the daemon never share one rotation state machine. No stderr layer (its
    /// stdio is nulled).
    Daemon,
    /// `thegn serve` (foreground, often in a container): writes the daemon's file
    /// (`thegn-daemon.log`) when requested, AND writes a stderr layer when stderr
    /// is not a TTY, so container log collectors (`fly logs`) see warnings and
    /// errors.
    Serve,
}

impl Role {
    fn log_file(&self) -> String {
        match self {
            Role::Cli => "thegn.log".into(),
            Role::Watch { session } => format!("watch-{}.log", crate::util::slugify(session)),
            Role::Host => "thegn.log".into(),
            Role::Daemon | Role::Serve => "thegn-daemon.log".into(),
        }
    }
    /// Whether this role gets a stderr sink. CLI: only when the env asked for
    /// logs. Serve: only when stderr is NOT a terminal (a container/log
    /// collector). The host, watch and plain daemon roles never get one.
    fn wants_stderr(&self, level_requested: bool, stderr_is_tty: bool) -> bool {
        match self {
            Role::Cli => level_requested,
            Role::Serve => !stderr_is_tty,
            Role::Host | Role::Watch { .. } | Role::Daemon => false,
        }
    }
    /// The process-kind discriminator stamped on every line and crash report.
    fn proc_kind(&self) -> diagnostics::ProcKind {
        match self {
            Role::Host => diagnostics::ProcKind::Host,
            Role::Daemon | Role::Serve => diagnostics::ProcKind::Daemon,
            Role::Cli | Role::Watch { .. } => diagnostics::ProcKind::Cli,
        }
    }
}

/// Baseline directive for records bridged in from the `log` crate.
///
/// `tokei` warns per file it cannot classify — `Unknown extension: crt`,
/// `Unknown MIME: …` — in bursts of ~500 within a single second, every time the
/// LOC scan runs. One session logged 14,917 of them. They are noise to us (the
/// scan's *result* is what we use), they drown real WARNs in the log, and they
/// land in the always-on in-memory ring that backs crash reports and the debug
/// bundle — a ring that is supposed to cost nothing while idle.
///
/// `tracing-log` preserves each record's original target (`tokei::…`, for
/// example); it does not normalize bridged records to `log`. These libraries
/// emit warnings for files they cannot classify during LOC scans, so those
/// records must be filtered by their real target in both the configured sink
/// and the always-on ring. These directives are appended last even when
/// `THEGN_LOG` is set, so a user filter cannot re-enable the noise.
const NOISY_LOG_DIRECTIVE: &str = concat!(
    "log=error,tokei=error,ignore=error,globset=error,",
    "tungstenite=off,tokio_tungstenite=off"
);

fn noisy_log_target(target: &str) -> bool {
    ["tokei", "ignore", "globset"].iter().any(|prefix| {
        target == *prefix
            || target
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with("::"))
    })
}

fn bridged_filter(base: &str) -> EnvFilter {
    EnvFilter::new(format!("{base},{NOISY_LOG_DIRECTIVE}"))
}

fn default_level_filter(level: LogLevel) -> EnvFilter {
    bridged_filter(level.as_str())
}

fn level_filter(default: LogLevel) -> EnvFilter {
    // `THEGN_LOG` (tracing directives) wins; else the configured level.
    match std::env::var("THEGN_LOG") {
        Ok(s) if !s.trim().is_empty() => {
            EnvFilter::builder().parse_lossy(format!("{s},{NOISY_LOG_DIRECTIVE}"))
        }
        _ => default_level_filter(default),
    }
}

/// Is a log level explicitly requested via the environment? `THEGN_LOG` (a
/// non-empty filter string) or `THEGN_LOG_LEVEL`. Used both to gate the CLI
/// stderr layer and to decide whether config's `[log] level` may reconcile in
/// (the environment always wins).
fn level_requested() -> bool {
    std::env::var_os("THEGN_LOG").is_some_and(|v| !v.to_string_lossy().trim().is_empty())
        || std::env::var_os("THEGN_LOG_LEVEL").is_some()
}

fn bridge_trace_target(path: Option<&str>, level_requested: bool) -> Option<PathBuf> {
    level_requested
        .then(|| path.map(PathBuf::from))
        .flatten()
        .filter(|path| path.is_absolute())
}

// The reload closure is type-erased: `reload::Handle<EnvFilter, S>`'s `S` is the
// full (branch-specific) registry stack, so we box a closure that calls
// `handle.reload(..)` instead of naming the type.
static LEVEL_RELOAD: OnceLock<Box<dyn Fn(EnvFilter) + Send + Sync>> = OnceLock::new();

/// Reconcile the level filter from config after config load (compositor). A
/// no-op when no sink was installed (no reload handle) — the always-on ring
/// layer is fixed at WARN and never reloads.
pub fn reload_level(level: LogLevel) {
    if let Some(f) = LEVEL_RELOAD.get() {
        // A configuration reconciliation never overrides an explicit request.
        if !level_requested() {
            f(default_level_filter(level));
        }
    }
}

/// The stderr mirror for [`Role::Serve`], or `None` when `on` is false. Generic
/// over the subscriber because each `install` branch stacks it on a different
/// registry type. Its level is fixed at install: only the compositor reloads.
fn serve_stderr_layer<S>(on: bool, cfg: &LogConfig) -> Option<impl Layer<S>>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    on.then(|| {
        tracing_subscriber::fmt::layer()
            .with_writer(io::stderr)
            .event_format(Brand {
                ansi: false,
                // The log collector stamps each line with its own time.
                timestamp: false,
                json: matches!(cfg.format, LogFormat::Json),
            })
            .with_filter(level_filter(cfg.level))
    })
}

/// The `[log]` settings `thegn serve` installs with. Serve's stderr feeds a log
/// collector, so an unconfigured level defaults to WARN instead of the usual
/// INFO. `level_configured` says `[log] level` was set by the config file, the
/// profile overlay or a `--set` override; `THEGN_LOG` and `THEGN_LOG_LEVEL` are
/// read here. Any of them keeps `cfg.level` untouched, so an explicit `info`
/// still means INFO.
pub fn serve_log_config(cfg: &LogConfig, level_configured: bool) -> LogConfig {
    let mut cfg = cfg.clone();
    if !level_configured && !level_requested() {
        cfg.level = LogLevel::Warn;
    }
    cfg
}

/// Install the global subscriber. Called unconditionally at process start: the
/// minimal WARN+ in-memory ring layer is ALWAYS installed (it does zero I/O
/// until a crash report or bundle reads it); a file/stderr sink is added only
/// when requested (`THEGN_LOG` / `[log]`), except that [`Role::Serve`] always
/// mirrors to a stderr that is not a terminal. Idempotent and
/// best-effort — a second call, or a failure to open the log file, is swallowed
/// so logging never aborts a run.
pub fn install(role: Role, cfg: &LogConfig) {
    diagnostics::set_proc_kind(role.proc_kind());
    // Mint the run id now (before the first frame) so every line carries it.
    let _ = diagnostics::run_id();

    let stderr_ansi = io::stderr().is_terminal();
    let file_json = matches!(cfg.format, LogFormat::Json);

    // The always-on ring: WARN and above only, minus bridged `log`-crate noise
    // (see `NOISY_LOG_DIRECTIVE` — tokei alone contributed 14,917 WARNs in one
    // session, which would evict thegn's own records from a fixed-size ring that
    // exists to explain a crash).
    //
    // Still a WARN ceiling: `EnvFilter` reports a `max_level_hint`, which for
    // these directives is WARN, so it participates in the global max-level
    // computation exactly as the previous `LevelFilter::WARN` did. With no sink
    // present every sub-WARN callsite still resolves to a cached "never" — the
    // same order of cost as having no subscriber at all, and zero I/O. The extra
    // per-event target match is paid only at WARN and above.
    let ring = RingLayer.with_filter(bridged_filter("warn"));

    // Sinks per role (see `Role`): a file for host/daemon/watch, stderr for a
    // CLI verb (and then only when the env asked for logs). `thegn serve` may
    // have both: the daemon's file plus a stderr mirror for log collectors.
    let want_file = cfg.file
        && matches!(
            role,
            Role::Host | Role::Daemon | Role::Serve | Role::Watch { .. }
        );
    let want_stderr = role.wants_stderr(level_requested(), stderr_ansi);
    let serve_stderr = want_stderr && matches!(role, Role::Serve);

    let (reload_filter, reload_handle) =
        tracing_subscriber::reload::Layer::new(level_filter(cfg.level));

    let mut has_sink = false;
    let installed = if want_file {
        match FileSink::open(cfg, &role.log_file()) {
            Ok(sink) => {
                let file_layer = tracing_subscriber::fmt::layer()
                    .with_writer(sink)
                    .event_format(Brand {
                        ansi: false,
                        // JSON carries its own `ts` field; the text sink prefixes
                        // a plain timestamp column.
                        timestamp: !file_json,
                        json: file_json,
                    })
                    .with_filter(reload_filter);
                let ok = tracing_subscriber::registry()
                    .with(ring)
                    .with(file_layer)
                    .with(serve_stderr_layer(serve_stderr, cfg))
                    .try_init()
                    .is_ok();
                if ok {
                    // best-effort: first-set-wins: the reload hook is registered once
                    let _ = LEVEL_RELOAD.set(Box::new(move |f| {
                        let _ = reload_handle.reload(f); // best-effort: advisory reload: a failed log-level reload keeps the current level
                    }));
                    has_sink = true;
                }
                ok
            }
            Err(e) => {
                // Can't log via tracing yet — say so on stderr directly.
                eprintln!("thegn: could not open log file: {e}");
                has_sink = serve_stderr;
                tracing_subscriber::registry()
                    .with(ring)
                    .with(serve_stderr_layer(serve_stderr, cfg))
                    .try_init()
                    .is_ok()
            }
        }
    } else if want_stderr && matches!(role, Role::Cli) {
        let stderr_layer = tracing_subscriber::fmt::layer()
            .with_writer(io::stderr)
            .event_format(Brand {
                ansi: stderr_ansi,
                timestamp: false,
                json: false,
            })
            .with_filter(reload_filter);
        let ok = tracing_subscriber::registry()
            .with(ring)
            .with(stderr_layer)
            .try_init()
            .is_ok();
        if ok {
            // best-effort: first-set-wins: the reload hook is registered once
            let _ = LEVEL_RELOAD.set(Box::new(move |f| {
                let _ = reload_handle.reload(f); // best-effort: advisory reload: a failed log-level reload keeps the current level
            }));
            has_sink = true;
        }
        ok
    } else {
        // No file. Ring only (no I/O until a crash/bundle reads it), plus the
        // stderr mirror for `thegn serve`.
        has_sink = serve_stderr;
        tracing_subscriber::registry()
            .with(ring)
            .with(serve_stderr_layer(serve_stderr, cfg))
            .try_init()
            .is_ok()
    };

    // `READY` means "a user-facing sink is installed" — `msg::*` consults it to
    // decide tracing vs a direct stderr write. The ring alone does NOT flip it,
    // so a plain CLI verb with logging off still prints branded errors to
    // stderr (its own surface) rather than swallowing them into the ring.
    if installed && has_sink {
        READY.store(true, Ordering::Relaxed);
    }
}

/// For stdio bridge verbs, install a tracing subscriber that writes only to
/// `THEGN_TRACE_FILE`. The bridge's stdout and stderr carry remote command
/// bytes, so an absent, relative, or unopenable path leaves logging disabled.
pub fn install_bridge_file_trace() -> bool {
    let path = std::env::var("THEGN_TRACE_FILE").ok();
    let Some(path) = bridge_trace_target(path.as_deref(), level_requested()) else {
        return false;
    };
    let Ok(sink) = BridgeFileSink::open(&path) else {
        return false;
    };
    let default_level = std::env::var("THEGN_LOG_LEVEL")
        .ok()
        .and_then(|level| LogLevel::from_str_any(&level))
        .unwrap_or_default();
    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(sink)
        .event_format(Brand {
            ansi: false,
            timestamp: true,
            json: false,
        })
        .with_filter(level_filter(default_level));
    tracing_subscriber::registry()
        .with(file_layer)
        .try_init()
        .is_ok()
}

// ---------------------------------------------------------------------------
// The panic hook: terminal restore first (never Drop-during-unwind), then a
// best-effort crash report + notice. See the module docs and `diagnostics`.
// ---------------------------------------------------------------------------

type RestoreFn = Arc<dyn Fn() + Send + Sync + 'static>;

static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
static PANIC_RESTORE: OnceLock<Mutex<Option<(std::thread::ThreadId, RestoreFn)>>> = OnceLock::new();
static RESTORE_DONE: AtomicBool = AtomicBool::new(false);
static CRASH_NOTICE: OnceLock<Mutex<File>> = OnceLock::new();

thread_local! {
    /// Prevent a panic inside a hook operation from recursively repeating it.
    static IN_PANIC_HOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Nesting depth of [`contain_panic`] on this thread.
    static CONTAIN_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Register the host's idempotent, non-panicking terminal-restore callback,
/// set immediately after entering raw mode + the alternate screen. Re-arms the
/// swap-once guard so the callback runs on the next panic/teardown.
pub fn register_panic_restore<F: Fn() + Send + Sync + 'static>(f: F) {
    let slot = PANIC_RESTORE.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = slot.lock() {
        *g = Some((std::thread::current().id(), Arc::new(f)));
    }
    RESTORE_DONE.store(false, Ordering::SeqCst);
}

/// Clear the restore callback on normal teardown (the compositor no longer owns
/// the screen).
pub fn clear_panic_restore() {
    if let Some(slot) = PANIC_RESTORE.get()
        && let Ok(mut g) = slot.lock()
    {
        *g = None;
    }
}

/// Run the registered restore callback AT MOST ONCE, whether reached from the
/// panic hook or from normal teardown. The swap-once atomic makes the second
/// caller a no-op. This function is panic-free by construction (a poisoned lock
/// is handled, the callback is contractually non-panicking), which is what lets
/// the hook call it during unwind without risking a double panic.
pub fn run_panic_restore_once() {
    let restore = PANIC_RESTORE
        .get()
        .and_then(|slot| slot.lock().ok())
        .and_then(|g| {
            g.as_ref()
                .filter(|(owner, _)| owner == &std::thread::current().id())
                .map(|(_, f)| Arc::clone(f))
        });
    let Some(restore) = restore else { return };
    if RESTORE_DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    restore();
}

/// Run `f`, catching a panic like `std::panic::catch_unwind`, for a UI-thread
/// recovery site that keeps the process (and the terminal) running. While a
/// panic is contained the panic hook still writes a crash report (tagged
/// `contained: true`) and logs it, but does NOT restore the terminal, does NOT
/// latch the restore-once guard, and does NOT print the crash notice.
pub fn contain_panic<F, R>(f: F) -> std::thread::Result<R>
where
    F: FnOnce() -> R + std::panic::UnwindSafe,
{
    struct Depth;
    impl Drop for Depth {
        fn drop(&mut self) {
            CONTAIN_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    CONTAIN_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
    let _depth = Depth;
    std::panic::catch_unwind(f)
}

fn panic_is_contained() -> bool {
    CONTAIN_DEPTH.with(|d| d.get() > 0)
}

fn restore_owner_is_another_thread() -> bool {
    PANIC_RESTORE
        .get()
        .and_then(|slot| slot.lock().ok())
        .and_then(|g| g.as_ref().map(|(owner, _)| *owner))
        .is_some_and(|owner| owner != std::thread::current().id())
}

/// Register a writer for the one-line crash notice — the host hands over a dup
/// of the ORIGINAL (pre-redirect) stderr so the user sees the notice in their
/// terminal even though the session redirected fd 2 to the log file.
pub fn register_crash_notice(file: File) {
    let _ = CRASH_NOTICE.set(Mutex::new(file)); // best-effort: first-set-wins: registered once
}

fn emit_crash_notice(s: &str) {
    let written = CRASH_NOTICE
        .get()
        .and_then(|writer| writer.lock().ok())
        .map(|mut file| file.write_all(s.as_bytes()));
    if !matches!(written, Some(Ok(()))) {
        let _ = io::stderr().lock().write_all(s.as_bytes());
    }
}

/// Install the process-wide panic hook. Unconditional and independent of
/// `THEGN_LOG`: restore the owning UI thread's terminal, write a best-effort
/// sanitized crash report, log the panic line when a tracing sink is available,
/// and print a sanitized notice through a fallible writer. Potentially panicking
/// stages are contained and the default hook is not delegated to because it
/// could print the original payload. Panics inside [`contain_panic`] skip the
/// terminal restore and the crash notice, but are still reported. Idempotent:
/// a second call is a no-op.
pub fn install_panic_hook() {
    if HOOK_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::panic::set_hook(Box::new(|info| {
        let already_in_hook = IN_PANIC_HOOK.with(|active| active.replace(true));
        if already_in_hook {
            return;
        }
        let _hook_guard = PanicHookGuard;
        let contained = panic_is_contained();
        let worker_panic = restore_owner_is_another_thread();
        if !contained {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_panic_restore_once();
            }));
        }
        let line = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::log_redact::redact_text(&panic_line(info))
        }))
        .unwrap_or_else(|_| "thegn panicked".to_string());
        let path = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let path = diagnostics::report_panic(&line, contained);
            // Keep panic events visible to existing log guards. The hook guard
            // makes a subscriber panic re-entry a no-op; catch_unwind contains it.
            tracing::error!(target: "thegn::panic", "{line}");
            path
        }))
        .ok()
        .flatten();
        if worker_panic || contained {
            return;
        }
        match path {
            Some(p) => emit_crash_notice(&format!(
                "\r\n{line}\r\nthegn crashed — report: {}\r\n",
                p.display()
            )),
            None => emit_crash_notice(&format!("\r\n{line}\r\nthegn crashed\r\n")),
        }
    }));
}

struct PanicHookGuard;

impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        IN_PANIC_HOOK.with(|active| active.set(false));
    }
}

/// Render the panic metadata in the conventional Rust hook shape.
pub fn panic_line(info: &std::panic::PanicHookInfo<'_>) -> String {
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("<unnamed>");
    let payload = info
        .payload()
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| info.payload().downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "Box<dyn Any>".into());
    let location = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "<unknown>".into());
    format!("thread '{name}' panicked at {location}:\n{payload}")
}

/// The always-on ring layer: it captures WARN-and-above events (its per-layer
/// `LevelFilter::WARN`, applied at the `install` call site, gates it) into the
/// in-memory ring, and does
/// nothing else. No I/O, no allocation beyond the bounded ring push; the crash
/// writer and the debug bundle are the only readers.
struct RingLayer;

impl<S> Layer<S> for RingLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        if noisy_log_target(meta.target()) && *meta.level() > Level::ERROR {
            return;
        }
        let mut v = RingVisitor::default();
        event.record(&mut v);
        let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
        let level = diagnostics::tracing_level_to_parser(meta.level());
        let wt = current_wt();
        // A Brand-shaped rendering so the ring tail in a crash report reads like
        // the log file. Identity (proc/run) is process-global at snapshot time,
        // so it is not repeated per line here.
        let mut original = format!("{ts}  {:<5} {}  ", meta.level().as_str(), meta.target());
        if let Some(w) = &wt {
            write!(original, "wt={w}  ").expect("writing to String cannot fail");
        }
        let message = crate::log_redact::redact_text(&v.msg);
        original.push_str(&message);
        diagnostics::ring_push(crate::log::parser::ParsedLog {
            timestamp: ts,
            level,
            message,
            original,
            worktree: wt,
            target: Some(meta.target().to_string()),
        });
    }
}

/// Collects a `tracing` event's `message` field (plus any structured kv) into a
/// single string for the ring. Best-effort formatting — the ring is evidence,
/// not a wire format.
#[derive(Default)]
struct RingVisitor {
    msg: String,
}

impl tracing::field::Visit for RingVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        if field.name() == "message" {
            let _ = write!(self.msg, "{value:?}"); // best-effort: String formatting cannot fail
        } else {
            if !self.msg.is_empty() {
                self.msg.push(' ');
            }
            let _ = write!(self.msg, "{}={value:?}", field.name()); // best-effort: String formatting cannot fail
        }
    }
}

/// The compact branded formatter, shared by both sinks.
///
/// stderr (tty): `✦ thegn  WARN  thegn::worktree  created tg/foo`
/// file:         `2026-06-05T12:00:00  WARN  thegn::worktree  created tg/foo`
struct Brand {
    ansi: bool,
    timestamp: bool,
    /// Emit a machine-readable JSON object per line (`[log] format = "json"`)
    /// instead of the branded text column. Mutually exclusive with `timestamp`
    /// (JSON carries its own `ts` field) and `ansi`.
    json: bool,
}

impl Brand {
    fn hue(level: &Level) -> &'static str {
        match *level {
            Level::ERROR => theme::RED,
            Level::WARN => theme::AMBER,
            Level::INFO => theme::DIM,
            Level::DEBUG => theme::FAINT,
            Level::TRACE => theme::GHOST,
        }
    }
}

impl<S, N> FormatEvent<S, N> for Brand
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let meta = event.metadata();
        let level = meta.level();
        let target = meta.target();

        if self.json {
            return self.format_json(ctx, writer, event, level, target);
        }

        if self.timestamp {
            // Local wall-clock via the already-present `chrono` dep.
            let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S");
            write!(writer, "{ts}  ")?;
        }

        if self.ansi {
            // Branded prefix: faint magenta star + level-hued level tag.
            write!(
                writer,
                "\x1b[38;2;{}m\u{2726}\x1b[0m \x1b[38;2;{}m{:<5}\x1b[0m \x1b[38;2;{}m{}\x1b[0m  ",
                theme::MAGENTA,
                Self::hue(level),
                level.as_str(),
                theme::FAINT,
                target,
            )?;
        } else {
            write!(writer, "{:<5} {}  ", level.as_str(), target)?;
        }

        // Process + run identity: a per-process discriminator (`host`/`daemon`/
        // `cli`) and a per-process run id, so a session can be correlated across
        // the compositor's and the daemon's log files. These sit alongside the
        // `wt=` token and are stripped from the visible message by both parsers.
        let proc = diagnostics::proc_kind_str();
        let run = diagnostics::run_id();
        if self.ansi {
            write!(
                writer,
                "\x1b[38;2;{}mproc={proc} run={run}\x1b[0m  ",
                theme::FAINT
            )?;
        } else {
            write!(writer, "proc={proc} run={run}  ")?;
        }

        // Worktree attribution: when the emitting thread is inside a `WtGuard`,
        // tag the line so the Logs panel can filter to the active worktree. The
        // ` wt=<slug>  ` token sits between target and message in a fixed spot the
        // parser (`log::parser::parse_log`) extracts and strips from the message.
        if let Some(wt) = current_wt() {
            if self.ansi {
                write!(writer, "\x1b[38;2;{}mwt={wt}\x1b[0m  ", theme::FAINT)?;
            } else {
                write!(writer, "wt={wt}  ")?;
            }
        }

        // The outer layer can enable ANSI independently of Brand (including
        // through its NO_COLOR default). Plain sinks must keep structured
        // fields plain as well as the prefix. Buffer with a non-ANSI writer so
        // secrets can be redacted before any field text reaches the sink.
        let mut fields = String::new();
        ctx.field_format()
            .format_fields(Writer::new(&mut fields), event)?;
        // Redact first, then neutralise line breaks: one event must stay one
        // physical line, or an embedded `\n` could forge a whole Brand-shaped
        // row (level, target, `wt=`) that `parse_log` would trust.
        let fields = crate::log_redact::redact_text(&fields);
        let fields = escape_line_breaks(&fields);
        if self.ansi {
            write!(writer, "{}", ansi_field_names(&fields))?;
        } else {
            write!(writer, "{fields}")?;
        }
        writeln!(writer)
    }
}

/// Escape `\n` / `\r` as the two-character sequences `\\n` / `\\r` so a
/// rendered event can never span more than one physical log line.
fn escape_line_breaks(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains(['\n', '\r']) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Reapply the default field formatter's ANSI name/equal styling after the
/// fields have been redacted in a plain scratch buffer. Since the formatter
/// exposes one rendered string, whitespace-separated `k=v` text inside the
/// message can also receive field styling.
fn ansi_field_names(fields: &str) -> String {
    let mut out = String::with_capacity(fields.len());
    let mut cursor = 0;
    for (start, token) in fields
        .split_inclusive(char::is_whitespace)
        .scan(0, |offset, piece| {
            let start = *offset;
            *offset += piece.len();
            Some((start, piece))
        })
    {
        let end = start + token.len();
        let content = token.trim_end_matches(char::is_whitespace);
        out.push_str(&fields[cursor..start]);
        if let Some((key, value)) = content.split_once('=')
            && !key.is_empty()
            && !key.chars().any(|ch| ":/?&#;".contains(ch))
        {
            out.push_str("\x1b[3m");
            out.push_str(key);
            out.push_str("\x1b[0m\x1b[2m=\x1b[0m");
            out.push_str(value);
            out.push_str(&token[content.len()..]);
        } else {
            out.push_str(token);
        }
        cursor = end;
    }
    out.push_str(&fields[cursor..]);
    out
}

impl Brand {
    /// Emit one newline-terminated JSON object: `{"ts":…,"level":…,"target":…,
    /// ["wt":…,]"msg":…}`. Keys mirror what `log::parser::parse_log` extracts
    /// (`ts`/`level`/`wt`/`msg`), so the Logs panel and `thegn logs` read it
    /// back losslessly. The message is the event's rendered fields (the default
    /// text field formatter), JSON-string-escaped.
    fn format_json<S, N>(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
        level: &Level,
        target: &str,
    ) -> std::fmt::Result
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
        N: for<'a> FormatFields<'a> + 'static,
    {
        // Render the event's fields (message + kv) into a scratch buffer, then
        // escape as a JSON string value.
        let mut fields = String::new();
        ctx.field_format()
            .format_fields(Writer::new(&mut fields), event)?;
        fields = crate::log_redact::redact_text(&fields);

        let ts = chrono::Local::now().to_rfc3339();
        write!(
            writer,
            "{{\"ts\":\"{}\",\"level\":\"{}\",\"target\":\"{}\",\"proc\":\"{}\",\"run\":\"{}\"",
            json_escape(&ts),
            json_escape(level.as_str()),
            json_escape(target),
            json_escape(diagnostics::proc_kind_str()),
            json_escape(diagnostics::run_id()),
        )?;
        if let Some(wt) = current_wt() {
            write!(writer, ",\"wt\":\"{}\"", json_escape(&wt))?;
        }
        write!(writer, ",\"msg\":\"{}\"}}", json_escape(&fields))?;
        writeln!(writer)
    }
}

/// Minimal JSON string escaping for the file JSON sink (control chars, quotes,
/// backslashes). Keeps the sink dependency-free; the reader uses `serde_json`.
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                write!(out, "\\u{:04x}", c as u32).expect("writing to String cannot fail")
            }
            c => out.push(c),
        }
    }
    out
}

/// A size-capped log writer: one-step rotation (`.log` → `.log.1` → … →
/// `.log.<max>`) once the active file passes `cap_bytes`. Cheap to clone (an
/// `Arc<Mutex<…>>`); locks per write.
#[derive(Clone)]
struct FileSink(Arc<Mutex<Rotating>>);

struct Rotating {
    path: PathBuf,
    name: String,
    dir: crate::fsperm::PrivateDir,
    _writer_marker: Option<File>,
    writer_marker_name: Option<String>,
    cap_bytes: u64,
    max_files: usize,
    file: File,
    size: u64,
}

#[derive(Clone)]
struct BridgeFileSink(Arc<Mutex<File>>);

impl BridgeFileSink {
    fn open(path: &Path) -> io::Result<Self> {
        let parent = path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "trace path has no parent")
        })?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "trace path has no valid file name",
                )
            })?;
        let dir = crate::fsperm::open_private_dir(parent)?;
        let file = dir.open_or_create_regular_nofollow_append(name)?;
        Ok(Self(Arc::new(Mutex::new(file))))
    }
}

impl Write for BridgeFileSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("bridge log lock"))?
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("bridge log lock"))?
            .flush()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BridgeFileSink {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl FileSink {
    fn open(cfg: &LogConfig, name: &str) -> io::Result<FileSink> {
        let dir = cfg.dir_path();
        if cfg.dir.trim().is_empty() {
            crate::fsperm::ensure_private_dir(&dir)?;
        } else {
            std::fs::create_dir_all(&dir)?;
        }
        let dir_handle = if cfg.dir.trim().is_empty() {
            crate::fsperm::open_private_dir(&dir)?
        } else {
            crate::fsperm::open_log_dir(&dir)?
        };
        let path = dir.join(name);
        let file = dir_handle.open_or_create_regular_nofollow_append(name)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        let marker_id = NEXT_FILE_SINK_MARKER.fetch_add(1, Ordering::Relaxed);
        let marker_name = format!("{name}.writer-start.{}.{}", std::process::id(), marker_id);
        let writer_marker = match dir_handle.open_or_create_regular_nofollow_append(&marker_name) {
            Ok(mut marker) => match marker.try_lock() {
                Ok(()) => {
                    if let Err(error) = marker
                        .set_len(0)
                        .and_then(|()| writeln!(marker, "{}", std::process::id()))
                    {
                        eprintln!(
                            "thegn could not record the writer start for {}: {error}",
                            path.display()
                        );
                        None
                    } else {
                        Some(marker)
                    }
                }
                Err(error) => {
                    eprintln!(
                        "thegn could not lock the writer-start marker for {}: {error}",
                        path.display()
                    );
                    None
                }
            },
            Err(error) => {
                eprintln!(
                    "thegn could not record the writer start for {}: {error}",
                    path.display()
                );
                None
            }
        };
        let writer_marker_name = writer_marker.as_ref().map(|_| marker_name);
        Ok(FileSink(Arc::new(Mutex::new(Rotating {
            path,
            name: name.to_owned(),
            dir: dir_handle,
            _writer_marker: writer_marker,
            writer_marker_name,
            cap_bytes: cfg.rotation_size_mb.max(1).saturating_mul(1024 * 1024),
            max_files: cfg.max_files.max(1),
            file,
            size,
        }))))
    }
}

impl Drop for Rotating {
    fn drop(&mut self) {
        drop(self._writer_marker.take());
        if let Some(name) = self.writer_marker_name.take()
            && let Err(error) = self.dir.remove_file(&name)
        {
            eprintln!("thegn could not remove its writer-start marker {name}: {error}");
        }
    }
}

impl Rotating {
    fn rotate(&mut self) -> io::Result<()> {
        self.rotate_with(|dir, name| dir.open_or_create_regular_nofollow_append(name))
    }

    fn rotate_with(
        &mut self,
        reopen: impl FnOnce(&crate::fsperm::PrivateDir, &str) -> io::Result<File>,
    ) -> io::Result<()> {
        // Shift .log.(n-1) → .log.n, dropping the oldest, then .log → .log.1.
        for n in (1..self.max_files).rev() {
            let from = self.numbered(n);
            let to = self.numbered(n + 1);
            if from.exists() {
                let _ = std::fs::rename(&from, &to); // best-effort: rotation is advisory: a failed rotate just keeps appending
            }
        }
        if let Err(error) = std::fs::rename(&self.path, self.numbered(1)) {
            eprintln!(
                "thegn log rotation could not rename {}: {error}; continuing to append to the active log",
                self.path.display()
            );
            return Ok(());
        }
        match reopen(&self.dir, &self.name) {
            Ok(file) => {
                self.file = file;
                self.size = 0;
            }
            Err(error) => {
                eprintln!(
                    "thegn log rotation moved {} but could not open a replacement: {error}; continuing to append to the rotated log until the active path is available",
                    self.path.display()
                );
            }
        }
        Ok(())
    }

    fn append(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.file.write(buf)?;
        self.size += written as u64;
        Ok(written)
    }

    fn numbered(&self, n: usize) -> PathBuf {
        let mut s = self.path.clone().into_os_string();
        s.push(format!(".{n}"));
        PathBuf::from(s)
    }
}

impl Write for FileSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut g = self.0.lock().map_err(|_| io::Error::other("log lock"))?;
        let lock_name = format!("{}.lock", g.name);
        let lock_file = g.dir.open_or_create_regular_nofollow(&lock_name)?;
        loop {
            match lock_file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            }
        }
        // Another process may have rotated since this sink last wrote. Reopen
        // the current active path under the shared lock before measuring or
        // appending, so no writer remains attached to a rotated inode.
        match g.dir.open_or_create_regular_nofollow_append(&g.name) {
            Ok(file) => {
                g.size = file.metadata().map(|m| m.len()).unwrap_or(g.size);
                g.file = file;
            }
            Err(error) => {
                eprintln!(
                    "thegn log sink {} is not a usable regular file: {error}; retaining the existing writer",
                    g.path.display()
                );
            }
        }
        // Never rotate an empty active file: a single oversized write would
        // otherwise shift real history down a slot (or, with `max_files = 1`,
        // overwrite `.1`) with an empty generation.
        if g.size > 0 && g.size + buf.len() as u64 > g.cap_bytes {
            g.rotate()?;
        }
        g.append(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("log lock"))?
            .file
            .flush()
    }
}

// `MakeWriter` for the fmt layer: hand back a cheap clone per event.
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for FileSink {
    type Writer = FileSink;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LogConfig;
    use std::process::{Command, Output};
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    #[derive(Clone)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufWriter {
        type Writer = BufWriter;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tg-log-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d); // best-effort: test setup: fresh scratch dir
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn oversized_write_into_empty_file_does_not_rotate() {
        // THE-3391: one event larger than the cap must not rename the empty
        // active file over `.1` (with `max_files = 1` that destroys history).
        let dir = tmp("rot-empty");
        let cfg = LogConfig {
            file: true,
            dir: dir.to_string_lossy().into_owned(),
            rotation_size_mb: 1,
            max_files: 1,
            ..LogConfig::default()
        };
        std::fs::write(dir.join("t.log.1"), b"older history\n").unwrap();
        let mut sink = FileSink::open(&cfg, "t.log").unwrap();
        sink.0.lock().unwrap().cap_bytes = 16;
        sink.write_all(b"an event much larger than the sixteen byte cap\n")
            .unwrap();
        sink.flush().unwrap();
        assert_eq!(
            std::fs::read(dir.join("t.log.1")).unwrap(),
            b"older history\n"
        );
        assert!(
            std::fs::read_to_string(dir.join("t.log"))
                .unwrap()
                .starts_with("an event much larger")
        );
        // The next write finds a non-empty, over-cap file and rotates normally.
        sink.write_all(b"next\n").unwrap();
        assert!(
            std::fs::read_to_string(dir.join("t.log.1"))
                .unwrap()
                .starts_with("an event much larger")
        );
        assert_eq!(std::fs::read(dir.join("t.log")).unwrap(), b"next\n");
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn huge_rotation_size_saturates_instead_of_overflowing() {
        // `rotation_size_mb` is a user u64; MiB → bytes must not overflow (a
        // debug panic at startup, or a wrapped tiny cap that rotates on every
        // write in release).
        let dir = tmp("huge-cap");
        let cfg = LogConfig {
            dir: dir.to_string_lossy().into_owned(),
            rotation_size_mb: u64::MAX / 1024,
            ..LogConfig::default()
        };
        let sink = FileSink::open(&cfg, "thegn.log").unwrap();
        assert_eq!(sink.0.lock().unwrap().cap_bytes, u64::MAX);
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup
    }

    #[test]
    fn bridge_trace_needs_an_absolute_path_and_a_level() {
        let absolute = tmp("bridge-target").join("bridge.trace");
        let absolute = absolute.to_string_lossy().into_owned();
        assert_eq!(bridge_trace_target(None, true), None);
        assert_eq!(bridge_trace_target(Some("trace.log"), true), None);
        assert_eq!(bridge_trace_target(Some(&absolute), false), None);
        assert!(!Path::new(&absolute).exists());
        assert_eq!(
            bridge_trace_target(Some(&absolute), true),
            Some(PathBuf::from(&absolute))
        );
    }

    #[test]
    fn bridge_file_sink_is_private_append_only_and_no_follow() {
        let dir = tmp("bridge-sink");
        crate::fsperm::restrict_dir_to_owner(&dir).unwrap();
        let path = dir.join("trace.log");
        {
            let mut sink = BridgeFileSink::open(&path).unwrap();
            sink.write_all(b"first\n").unwrap();
        }
        {
            let mut sink = BridgeFileSink::open(&path).unwrap();
            sink.write_all(b"second\n").unwrap();
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"first\nsecond\n");
        if let Some(mode) = crate::fsperm::mode_bits(&path).unwrap() {
            assert_eq!(mode, 0o600);
        }

        let victim = dir.join("victim.log");
        std::fs::write(&victim, b"untouched\n").unwrap();
        let link = dir.join("trace-link.log");
        if crate::fsperm::create_symlink(&victim, &link, false).is_ok() {
            assert!(BridgeFileSink::open(&link).is_err());
            assert_eq!(std::fs::read(&victim).unwrap(), b"untouched\n");
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_sink_creates_and_reopens_owner_only_while_preserving_records() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tmp("private-file-sink");
        let cfg = LogConfig {
            file: true,
            dir: dir.to_string_lossy().into_owned(),
            ..LogConfig::default()
        };
        let path = dir.join("active.log");
        let mut fresh = FileSink::open(&cfg, "active.log").unwrap();
        fresh.write_all(b"fresh record\n").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(fresh);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut reopened = FileSink::open(&cfg, "active.log").unwrap();
        reopened.write_all(b"reopened record\n").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "fresh record\nreopened record\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn file_sink_rotation_keeps_both_generations_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tmp("private-rotation");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = LogConfig {
            file: true,
            dir: dir.to_string_lossy().into_owned(),
            max_files: 2,
            ..LogConfig::default()
        };
        let mut sink = FileSink::open(&cfg, "active.log").unwrap();
        sink.0.lock().unwrap().cap_bytes = 8;
        sink.write_all(b"old record\n").unwrap();
        sink.write_all(b"new record\n").unwrap();

        for path in [dir.join("active.log"), dir.join("active.log.1")] {
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::read(dir.join("active.log.1")).unwrap(),
            b"old record\n"
        );
        assert_eq!(
            std::fs::read(dir.join("active.log")).unwrap(),
            b"new record\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn audit_sink_creates_and_reopens_owner_only_without_losing_records() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tmp("private-audit");
        audit_to_dir(&dir, "fresh audit record");
        let path = dir.join("audit.log");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        audit_to_dir(&dir, "reopened audit record");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let records = std::fs::read_to_string(&path).unwrap();
        assert!(records.contains("fresh audit record"), "{records}");
        assert!(records.contains("reopened audit record"), "{records}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn audit_append_preserves_shared_parent_and_accepts_write_only_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tmp("audit-shared-write-only");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = dir.join("audit.log");
        std::fs::write(&path, b"prior audit record\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200)).unwrap();

        audit_to_dir(&dir, "new audit record");

        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2);
        let records = std::fs::read_to_string(&path).unwrap();
        assert!(records.contains("prior audit record"), "{records}");
        assert!(records.contains("new audit record"), "{records}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn startup_rotation_secures_loose_audit_generation_and_replacement() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tmp("private-audit-rotation");
        let active = dir.join("audit.log");
        let history = vec![b'a'; 2 * 1024 * 1024];
        std::fs::write(&active, &history).unwrap();
        std::fs::set_permissions(&active, std::fs::Permissions::from_mode(0o644)).unwrap();

        rotate_if_over(&active, 1);
        audit_to_dir(&dir, "replacement audit event");

        for path in [active, dir.join("audit.log.1")] {
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(std::fs::read(dir.join("audit.log.1")).unwrap(), history);
        assert!(
            std::fs::read_to_string(dir.join("audit.log"))
                .unwrap()
                .contains("replacement audit event")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn startup_rotation_handles_write_only_and_read_only_logs() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tmp("startup-rotation-access-modes");
        for (name, mode) in [("write-only.log", 0o200), ("read-only.log", 0o400)] {
            let path = dir.join(name);
            let history = vec![name.as_bytes()[0]; 2 * 1024 * 1024];
            std::fs::write(&path, &history).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            rotate_if_over(&path, 1);
            assert_eq!(
                std::fs::read(path.with_file_name(format!("{name}.1"))).unwrap(),
                history
            );
            assert!(!path.exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn startup_rotation_preserves_replacement_and_prior_generation() {
        let dir = tmp("startup-rotation-replaced-source");
        let active = dir.join("active.log");
        let history = dir.join("active.log.1");
        std::fs::write(&active, vec![b'x'; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&history, b"prior generation\n").unwrap();

        let rotated = crate::fsperm::rotate_log_if_over_with_hook(&active, 1024 * 1024, || {
            std::fs::remove_file(&active).unwrap();
            std::fs::write(&active, b"replacement entry\n").unwrap();
        })
        .unwrap();

        assert!(!rotated);
        assert_eq!(std::fs::read(&active).unwrap(), b"replacement entry\n");
        assert_eq!(std::fs::read(&history).unwrap(), b"prior generation\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_sink_writes_and_rotates() {
        let dir = tmp("rot");
        let cfg = LogConfig {
            file: true,
            dir: dir.to_string_lossy().into_owned(),
            rotation_size_mb: 1, // cap is forced below via direct field poke
            max_files: 3,
            ..LogConfig::default()
        };
        let mut sink = FileSink::open(&cfg, "t.log").unwrap();
        // Shrink the cap so we don't write a megabyte in a test.
        sink.0.lock().unwrap().cap_bytes = 64;
        for _ in 0..10 {
            sink.write_all(b"0123456789ABCDEF0123456789\n").unwrap();
        }
        sink.flush().unwrap();
        // Active file + at least one rotated file exist.
        assert!(dir.join("t.log").exists());
        assert!(dir.join("t.log.1").exists());
        // Never keep more than max_files rotations.
        assert!(!dir.join("t.log.4").exists());
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn file_sink_serializes_two_writers_across_rotation() {
        let dir = tmp("rot-two-writers");
        let cfg = LogConfig {
            file: true,
            dir: dir.to_string_lossy().into_owned(),
            rotation_size_mb: 1,
            max_files: 3,
            ..LogConfig::default()
        };
        let mut first = FileSink::open(&cfg, "shared.log").unwrap();
        let mut second = FileSink::open(&cfg, "shared.log").unwrap();
        first.0.lock().unwrap().cap_bytes = 32;
        second.0.lock().unwrap().cap_bytes = 32;

        first
            .write_all(b"first writer payload that exceeds cap\n")
            .unwrap();
        second.write_all(b"second\n").unwrap();
        first.write_all(b"first again\n").unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.join("shared.log.1")).unwrap(),
            "first writer payload that exceeds cap\n"
        );
        let active = std::fs::read_to_string(dir.join("shared.log")).unwrap();
        assert!(active.contains("second\n"));
        assert!(active.contains("first again\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_sink_keeps_size_and_writer_when_active_rename_fails() {
        let dir = tmp("rot-rename-failure");
        let cfg = LogConfig {
            file: true,
            dir: dir.to_string_lossy().into_owned(),
            rotation_size_mb: 1,
            max_files: 2,
            ..LogConfig::default()
        };
        let mut sink = FileSink::open(&cfg, "active.log").unwrap();
        sink.0.lock().unwrap().cap_bytes = 8;
        sink.write_all(b"oversized\n").unwrap();
        std::fs::create_dir(dir.join("active.log.1")).unwrap();
        // A non-empty `.2` blocks the shift, so `.1` stays a directory and the
        // active rename fails.
        std::fs::create_dir_all(dir.join("active.log.2").join("occupied")).unwrap();
        sink.write_all(b"still writable\n").unwrap();
        assert_eq!(sink.0.lock().unwrap().size, 25);
        assert_eq!(
            std::fs::read_to_string(dir.join("active.log")).unwrap(),
            "oversized\nstill writable\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_sink_keeps_rotated_writer_when_replacement_open_fails() {
        let dir = tmp("rot-reopen-failure");
        let cfg = LogConfig {
            file: true,
            dir: dir.to_string_lossy().into_owned(),
            rotation_size_mb: 1,
            max_files: 2,
            ..LogConfig::default()
        };
        let mut sink = FileSink::open(&cfg, "active.log").unwrap();
        sink.write_all(b"retained history\n").unwrap();
        {
            let mut rotating = sink.0.lock().unwrap();
            let size = rotating.size;
            rotating
                .rotate_with(|_, _| Err(io::Error::other("injected reopen failure")))
                .unwrap();
            assert_eq!(rotating.size, size);
            rotating.append(b"still writable\n").unwrap();
            assert_eq!(rotating.size, size + 15);
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("active.log.1")).unwrap(),
            "retained history\nstill writable\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn file_sink_rejects_fifo_without_opening_it() {
        let dir = tmp("nonregular");
        let fifo = dir.join("fifo.log");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        let victim = dir.join("victim.log");
        std::fs::write(&victim, b"untouched\n").unwrap();
        let link = dir.join("linked.log");
        crate::fsperm::create_symlink(&victim, &link, false).unwrap();
        let cfg = LogConfig {
            file: true,
            dir: dir.to_string_lossy().into_owned(),
            ..LogConfig::default()
        };
        assert!(FileSink::open(&cfg, "fifo.log").is_err());
        assert!(FileSink::open(&cfg, "linked.log").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched\n");

        let mut sink = FileSink::open(&cfg, "rotate.log").unwrap();
        sink.write_all(b"rotated history\n").unwrap();
        {
            let mut rotating = sink.0.lock().unwrap();
            rotating
                .rotate_with(|dir, name| {
                    crate::fsperm::create_symlink(&victim, &dir.path().join(name), false)?;
                    dir.open_or_create_regular_nofollow_append(name)
                })
                .unwrap();
            rotating.append(b"still writable\n").unwrap();
        }
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched\n");
        assert_eq!(
            std::fs::read_to_string(dir.join("rotate.log.1")).unwrap(),
            "rotated history\nstill writable\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_escape_handles_specials() {
        assert_eq!(json_escape("plain"), "plain");
        assert_eq!(json_escape("a\"b\\c"), "a\\\"b\\\\c");
        assert_eq!(json_escape("l1\nl2\ttab"), "l1\\nl2\\ttab");
        assert_eq!(json_escape("left\rright"), "left\\rright");
        // Control char below 0x20 → \u escape.
        assert_eq!(json_escape("\u{0007}"), "\\u0007");
    }

    #[test]
    fn json_sink_emits_parseable_json_with_timestamp() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let layer = tracing_subscriber::fmt::layer()
            .with_writer(BufWriter(buf.clone()))
            .event_format(Brand {
                ansi: false,
                timestamp: false,
                json: true,
            });
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            let _g = enter_wt("app-feat");
            tracing::error!(target: "thegn::db", "exploded");
        });

        let line = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let line = line.trim();
        // A real JSON object (regression: the old code emitted plain text and
        // dropped the timestamp for format = "json").
        let v: serde_json::Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("not JSON: {e}: {line:?}"));
        assert_eq!(v["level"], "ERROR");
        assert_eq!(v["target"], "thegn::db");
        assert_eq!(v["wt"], "app-feat");
        assert!(v["msg"].as_str().unwrap().contains("exploded"));
        // Timestamp is present and RFC3339-parseable.
        let ts = v["ts"].as_str().expect("ts field");
        assert!(chrono::DateTime::parse_from_rfc3339(ts).is_ok(), "ts={ts}");

        // And the parser round-trips it back into a ParsedLog.
        let parsed = crate::log::parser::parse_log(line);
        assert_eq!(parsed.level, crate::log::parser::LogLevel::Error);
        assert_eq!(parsed.worktree.as_deref(), Some("app-feat"));
        assert!(parsed.message.contains("exploded"));
    }

    #[test]
    fn env_filter_prefers_thegn_log() {
        {
            let _env = crate::testenv::EnvGuard::unset(&["THEGN_LOG", "THEGN_LOG_LEVEL"]);
            let filter = level_filter(LogLevel::Info).to_string();
            assert!(filter.contains("info"), "{filter}");
            assert!(filter.contains("log=error"), "{filter}");
            assert!(filter.contains("tokei=error"), "{filter}");
            assert!(filter.contains("tungstenite=off"), "{filter}");
            assert!(!level_requested());
        }
        {
            let _env = crate::testenv::EnvGuard::set(&[("THEGN_LOG", "thegn_core=trace")]);
            let filter = level_filter(LogLevel::Warn).to_string();
            assert!(filter.contains("thegn_core=trace"), "{filter}");
            for directive in NOISY_LOG_DIRECTIVE.split(',') {
                assert!(filter.contains(directive), "{filter}");
            }
            assert!(level_requested());
        }
        {
            let _env = crate::testenv::EnvGuard::mutate_pairs(&[
                ("THEGN_LOG", Some("   ")),
                ("THEGN_LOG_LEVEL", Some("debug")),
            ]);
            let filter = level_filter(LogLevel::Error).to_string();
            assert!(filter.contains("error"), "{filter}");
            assert!(level_requested());
        }
    }

    #[test]
    fn noisy_log_target_table() {
        for (target, expected) in [
            ("tokei", true),
            ("tokei::language", true),
            ("ignore", true),
            ("ignore::gitignore", true),
            ("globset", true),
            ("globset::glob", true),
            ("thegn::x", false),
            ("tokei_extra", false),
            ("log", false),
        ] {
            assert_eq!(noisy_log_target(target), expected, "target={target}");
        }
    }

    #[test]
    fn trace_filter_drops_tungstenite_ticket_and_frame_bodies() {
        let ticket = "slack-socket-ticket-sentinel";
        let message = "slack-event-body-sentinel";
        let output = Arc::new(Mutex::new(Vec::new()));
        let layer = tracing_subscriber::fmt::layer()
            .with_writer(BufWriter(output.clone()))
            .event_format(Brand {
                ansi: false,
                timestamp: false,
                json: false,
            });
        let filter = EnvFilter::new("trace,tungstenite=off,tokio_tungstenite=off");
        let subscriber = tracing_subscriber::registry().with(filter).with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!(
                target: "tungstenite::handshake::client",
                "request GET /?ticket={ticket}"
            );
            tracing::trace!(
                target: "tungstenite::protocol::mod",
                "Received message {message}"
            );
        });
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert!(!output.contains(ticket), "{output}");
        assert!(!output.contains(message), "{output}");
        assert!(output.is_empty(), "{output}");
    }

    #[test]
    fn over_cap_respects_mib_boundary() {
        assert!(!over_cap(0, 5));
        assert!(!over_cap(5 * 1024 * 1024, 5)); // exactly at the cap
        assert!(over_cap(5 * 1024 * 1024 + 1, 5));
        assert!(!over_cap(u64::MAX, 0)); // cap 0 disables
    }

    #[test]
    fn rotate_if_over_renames_when_large() {
        let dir = tmp("rot-over");
        let path = dir.join("big.log");
        std::fs::write(&path, vec![0u8; 2 * 1024 * 1024]).unwrap();
        rotate_if_over(&path, 1); // 2 MiB > 1 MiB cap
        assert!(!path.exists());
        assert!(dir.join("big.log.1").exists());
        // A small file under the cap is left alone.
        std::fs::write(&path, b"small").unwrap();
        rotate_if_over(&path, 1);
        assert!(path.exists());
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn wt_slug_binds_complete_path_with_bounded_display_label() {
        let first = wt_slug(Path::new("/repos/a/feat_x"));
        let second = wt_slug(Path::new("/repos/b/feat-x"));
        assert_ne!(first, second);
        assert_ne!(wt_slug(Path::new("/a/x")), wt_slug(Path::new("/b/x")));
        assert_ne!(
            wt_slug(Path::new("/repo/feature")),
            wt_slug(Path::new("/repo/Feature"))
        );
        assert_ne!(
            wt_slug(Path::new("/repo/feat.x")),
            wt_slug(Path::new("/repo/feat-x"))
        );
        assert_ne!(
            wt_slug(Path::new("/repo/café")),
            wt_slug(Path::new("/repo/cafe\u{301}"))
        );
        assert!(wt_slug(Path::new("/")).starts_with("worktree."));
        assert_eq!(first, wt_slug(Path::new("/repos/a/feat_x")));
        assert!(first.starts_with("feat-x."));
        assert!(first.len() <= 32 + 1 + 64);
        assert!(!first.chars().any(char::is_whitespace));
        assert!(!first.contains('='));
        assert_eq!(wt_slug(Path::new("")), "");
    }

    #[test]
    fn wt_slug_normalizes_trailing_separator() {
        assert_eq!(
            wt_slug(Path::new("/repos/a/wt/")),
            wt_slug(Path::new("/repos/a/wt"))
        );
    }

    #[test]
    fn wt_slug_resolves_existing_symlink_aliases() {
        let root = tmp("wt-alias");
        let checkout = root.join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        let alias = root.join("alias");
        if let Err(error) = crate::fsperm::create_symlink(&checkout, &alias, true) {
            tracing::debug!(%error, "skipping worktree symlink alias test");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }

        assert_eq!(wt_slug(&checkout), wt_slug(&alias));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wt_slug_marks_paths_outside_identity_bound_unbound() {
        let long_path = "x".repeat(crate::identity::MAX_IDENTITY_BYTES);
        let tag = wt_slug(Path::new(&long_path));
        assert!(tag.ends_with(".unbound"));
        assert!(tag.len() <= 32 + ".unbound".len());
    }

    #[test]
    fn enter_wt_sets_and_restores_thread_tag() {
        assert!(current_wt().is_none());
        {
            let _g = enter_wt("wt-a");
            assert_eq!(current_wt().as_deref(), Some("wt-a"));
            {
                // Nested guard overrides, then restores the outer tag on drop.
                let _g2 = enter_wt("wt-b");
                assert_eq!(current_wt().as_deref(), Some("wt-b"));
            }
            assert_eq!(current_wt().as_deref(), Some("wt-a"));
        }
        assert!(current_wt().is_none());
        // An empty slug is a no-op tag (host-global).
        let _g = enter_wt("");
        assert!(current_wt().is_none());
    }

    #[test]
    fn panic_line_has_thread_location_and_payload() {
        let caught = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = caught.clone();
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            *sink.lock().unwrap() = panic_line(info);
        }));
        let r = std::thread::Builder::new()
            .name("boom-thread".into())
            .spawn(|| {
                let v: Vec<u8> = Vec::new();
                let _ = v[3];
            })
            .unwrap()
            .join();
        std::panic::set_hook(prev);
        assert!(r.is_err());
        let line = caught.lock().unwrap().clone();
        assert!(
            line.starts_with("thread 'boom-thread' panicked at "),
            "{line}"
        );
        assert!(line.contains("log_trace.rs"), "{line}");
        assert!(line.contains("index out of bounds"), "{line}");
        // the e2e guard's patterns match
        let re = regex::Regex::new("thread '.*' panicked|index out of bounds").unwrap();
        assert!(re.is_match(&line));
    }

    #[test]
    fn role_selects_sink_name_stderr_and_process_kind() {
        let watch = Role::Watch {
            session: "Pair Session/One".into(),
        };
        assert_eq!(Role::Cli.log_file(), "thegn.log");
        assert_eq!(watch.log_file(), "watch-pair-session-one.log");
        assert_eq!(Role::Host.log_file(), "thegn.log");
        assert_eq!(Role::Daemon.log_file(), "thegn-daemon.log");
        assert_eq!(Role::Serve.log_file(), "thegn-daemon.log");

        for level_requested in [false, true] {
            for stderr_is_tty in [false, true] {
                let wants = |role: &Role| role.wants_stderr(level_requested, stderr_is_tty);
                assert_eq!(wants(&Role::Cli), level_requested);
                assert_eq!(wants(&Role::Serve), !stderr_is_tty);
                assert!(!wants(&watch));
                assert!(!wants(&Role::Host));
                assert!(!wants(&Role::Daemon));
            }
        }

        assert_eq!(Role::Cli.proc_kind(), diagnostics::ProcKind::Cli);
        assert_eq!(watch.proc_kind(), diagnostics::ProcKind::Cli);
        assert_eq!(Role::Host.proc_kind(), diagnostics::ProcKind::Host);
        assert_eq!(Role::Daemon.proc_kind(), diagnostics::ProcKind::Daemon);
        assert_eq!(Role::Serve.proc_kind(), diagnostics::ProcKind::Daemon);
    }

    #[test]
    fn text_formatter_covers_plain_timestamped_and_ansi_worktree_forms() {
        for timestamp in [false, true] {
            let plain = Arc::new(Mutex::new(Vec::new()));
            let plain_layer = tracing_subscriber::fmt::layer()
                // Deliberately disagree with Brand, independently of NO_COLOR:
                // cover both redirected CLI stderr and timestamped file output.
                .with_ansi(true)
                .with_writer(BufWriter(plain.clone()))
                .event_format(Brand {
                    ansi: false,
                    timestamp,
                    json: false,
                });
            tracing::subscriber::with_default(
                tracing_subscriber::registry().with(plain_layer),
                || {
                    tracing::info!(target: "thegn::plain", count = 2, healthy = true, "plain message");
                },
            );
            let plain = String::from_utf8(plain.lock().unwrap().clone()).unwrap();
            assert!(plain.contains("INFO  thegn::plain"), "{plain:?}");
            assert!(plain.contains("proc=cli run="), "{plain:?}");
            assert!(
                plain.contains("plain message count=2 healthy=true"),
                "{plain:?}"
            );
            assert!(!plain.contains("\u{1b}["), "{plain:?}");
            assert_eq!(plain.starts_with("INFO"), !timestamp, "{plain:?}");
        }

        let ansi = Arc::new(Mutex::new(Vec::new()));
        let ansi_layer = tracing_subscriber::fmt::layer()
            .with_ansi(true)
            .with_writer(BufWriter(ansi.clone()))
            .event_format(Brand {
                ansi: true,
                timestamp: false,
                json: false,
            });
        tracing::subscriber::with_default(tracing_subscriber::registry().with(ansi_layer), || {
            let _guard = enter_wt("feature-a");
            tracing::error!(target: "thegn::ansi", reason = "bad", "ansi message");
        });
        let ansi = String::from_utf8(ansi.lock().unwrap().clone()).unwrap();
        assert!(ansi.contains("\u{2726}"), "{ansi:?}");
        assert!(ansi.contains("\u{1b}[38;2;"), "{ansi:?}");
        assert!(ansi.contains("wt=feature-a"), "{ansi:?}");
        assert!(ansi.contains("ansi message"), "{ansi:?}");
        assert!(ansi.contains("\x1b[3mreason\x1b[0m"), "{ansi:?}");
    }

    #[test]
    fn text_formatter_redacts_file_values_and_url_userinfo_in_plain_and_ansi() {
        let sentinel = "brand-redaction-sentinel";
        for ansi in [false, true] {
            let buf = Arc::new(Mutex::new(Vec::new()));
            let layer = tracing_subscriber::fmt::layer()
                .with_ansi(ansi)
                .with_writer(BufWriter(buf.clone()))
                .event_format(Brand {
                    ansi,
                    timestamp: false,
                    json: false,
                });
            tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
                tracing::warn!(
                    target: "thegn::redaction",
                    secret = format!("file:{sentinel}"),
                    url = %format!("https://user:{sentinel}@build-host-1.example/path"),
                    "formatter sentinel event"
                );
            });
            let line = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
            assert!(line.contains("formatter sentinel event"), "{line:?}");
            assert!(!line.contains(sentinel), "{line:?}");
        }
    }

    #[test]
    fn text_formatter_escapes_embedded_newlines_so_rows_cannot_be_forged() {
        // THE-3391: a message or field carrying `\n` must not produce a second
        // physical line that `parse_log` reads back as a genuine ERROR row
        // attributed to another worktree.
        let forged = "2026-07-03T10:00:00  ERROR  thegn::host  wt=other-wt  fake";
        for ansi in [false, true] {
            let buf = Arc::new(Mutex::new(Vec::new()));
            let layer = tracing_subscriber::fmt::layer()
                .with_ansi(ansi)
                .with_writer(BufWriter(buf.clone()))
                .event_format(Brand {
                    ansi,
                    timestamp: true,
                    json: false,
                });
            {
                let _worktree = enter_wt("original-wt");
                tracing::subscriber::with_default(
                    tracing_subscriber::registry().with(layer),
                    || {
                        tracing::error!(
                            target: "thegn::inject",
                            detail = %format!("y\r\n{forged}"),
                            "x\n{forged}"
                        );
                    },
                );
            }
            let out = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
            assert_eq!(out.matches('\n').count(), 1, "{out:?}");
            assert!(!out.contains('\r'), "{out:?}");
            assert!(out.contains("x\\n2026-07-03T10:00:00"), "{out:?}");
            if !ansi {
                for line in out.lines() {
                    let row = crate::log::parser::parse_log(line);
                    assert_eq!(row.level, crate::log::parser::LogLevel::Error, "{line:?}");
                    assert_eq!(row.worktree.as_deref(), Some("original-wt"), "{line:?}");
                    assert_eq!(row.target.as_deref(), Some("thegn::inject"), "{line:?}");
                }
            }
        }
    }

    #[test]
    fn json_formatter_redacts_secrets_and_remains_valid_json() {
        let sentinel = "json-redaction-sentinel";
        let buf = Arc::new(Mutex::new(Vec::new()));
        let layer = tracing_subscriber::fmt::layer()
            .with_writer(BufWriter(buf.clone()))
            .event_format(Brand {
                ansi: false,
                timestamp: false,
                json: true,
            });
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            tracing::error!(
                target: "thegn::redaction",
                secret = format!("file:{sentinel}"),
                "https://user:{sentinel}@build-host-1.example/path"
            );
        });
        let line = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert!(
            !value["msg"].as_str().unwrap().contains(sentinel),
            "{value}"
        );
    }

    #[test]
    fn ring_layer_redacts_message_and_original() {
        let sentinel = "ring-redaction-sentinel";
        let subscriber = tracing_subscriber::registry().with(RingLayer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(
                target: "thegn::ring-redaction-test",
                secret = format!("file:{sentinel}"),
                "Authorization: Bearer {sentinel} https://user:{sentinel}@build-host-1.example/path"
            );
        });
        let line = diagnostics::ring_snapshot()
            .into_iter()
            .find(|line| line.contains("thegn::ring-redaction-test"))
            .expect("redaction event is in the ring");
        assert!(!line.contains(sentinel), "{line}");
    }

    #[test]
    fn formatter_hues_cover_every_tracing_level() {
        assert_eq!(Brand::hue(&Level::ERROR), theme::RED);
        assert_eq!(Brand::hue(&Level::WARN), theme::AMBER);
        assert_eq!(Brand::hue(&Level::INFO), theme::DIM);
        assert_eq!(Brand::hue(&Level::DEBUG), theme::FAINT);
        assert_eq!(Brand::hue(&Level::TRACE), theme::GHOST);
    }

    #[test]
    fn json_formatter_without_worktree_escapes_structured_fields() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(true)
            .with_writer(BufWriter(buf.clone()))
            .event_format(Brand {
                ansi: false,
                timestamp: false,
                json: true,
            });
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            tracing::warn!(
                target: "thegn::json\"target",
                detail = "line one\nline two",
                "quoted \"message\""
            );
        });
        let line = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(value["level"], "WARN");
        assert_eq!(value["target"], "thegn::json\"target");
        assert!(value.get("wt").is_none());
        assert!(value["msg"].as_str().unwrap().contains("quoted"));
        assert!(value["msg"].as_str().unwrap().contains("line one"));
        assert!(!value["msg"].as_str().unwrap().contains('\u{1b}'));
    }

    #[test]
    fn ring_layer_records_message_fields_and_worktree() {
        let tag = wt_slug(Path::new("/repos/a/ring-feature"));
        let subscriber = tracing_subscriber::registry().with(RingLayer);
        tracing::subscriber::with_default(subscriber, || {
            let _guard = enter_wt(tag.clone());
            tracing::warn!(
                target: "thegn::ring-test",
                answer = 42,
                healthy = true,
                "ring message"
            );
        });
        let snapshot = diagnostics::ring_snapshot();
        let line = snapshot
            .iter()
            .find(|line| line.contains("thegn::ring-test"))
            .unwrap_or_else(|| panic!("ring event missing from {snapshot:?}"));
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains("thegn::ring-test"), "{line}");
        assert!(line.contains(&format!("wt={tag}")), "{line}");
        assert!(line.contains("ring message"), "{line}");
        assert!(line.contains("answer=42"), "{line}");
        assert!(line.contains("healthy=true"), "{line}");
    }

    #[test]
    fn contain_panic_depth_unwinds_on_panic_and_nests() {
        assert!(!panic_is_contained());
        let ok = contain_panic(|| {
            assert!(panic_is_contained());
            let inner: std::thread::Result<()> = contain_panic(|| {
                assert!(panic_is_contained());
                std::panic::resume_unwind(Box::new("inner"));
            });
            assert!(inner.is_err());
            assert!(panic_is_contained());
            7
        });
        assert_eq!(ok.unwrap(), 7);
        assert!(!panic_is_contained());
        let err: std::thread::Result<()> = contain_panic(|| {
            std::panic::resume_unwind(Box::new("outer"));
        });
        assert!(err.is_err());
        assert!(!panic_is_contained());
    }

    fn run_install_child(case: &str, dir: &Path) -> Output {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "log_trace::tests::install_child_case",
                "--nocapture",
            ])
            .env("THEGN_LOG_TRACE_INSTALL_CASE", case)
            .env("THEGN_LOG_TRACE_TEST_DIR", dir)
            .env("THEGN_DIR", dir.join("thegn-home"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("LOCALAPPDATA", dir.join("state"))
            .env("USERPROFILE", dir.join("home"))
            .env_remove("NO_COLOR")
            .env_remove("THEGN_LOG")
            .env_remove("THEGN_LOG_LEVEL");
        if case == "cli" {
            command.env("THEGN_LOG", "debug");
        } else if case == "host-filter-override" {
            command.env("THEGN_LOG", "warn,log=warn");
        } else if case == "serve-env-filter" {
            command.env("THEGN_LOG", "info");
        } else if case == "serve-env-level" {
            command.env("THEGN_LOG_LEVEL", "info");
        }
        command.output().unwrap()
    }

    #[test]
    fn install_process_paths_are_isolated_and_observable() {
        for case in [
            "ring",
            "host-text",
            "host-json",
            "host-filter",
            "host-config-dedup",
            "host-filter-override",
            "cli",
            "daemon-default",
            "serve-default",
            "serve-level",
            "serve-info",
            "serve-env-filter",
            "serve-env-level",
            "serve-json-file",
            "serve-bad-file",
            "bad-file",
            "restore",
            "poison",
            "panic",
            "contained",
        ] {
            let dir = tmp(&format!("child-{case}"));
            let output = run_install_child(case, &dir);
            assert!(
                output.status.success(),
                "case={case} status={} stdout={} stderr={}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if case == "host-text" {
                let log = std::fs::read_to_string(dir.join("thegn.log")).unwrap();
                assert!(log.contains("installed host text"), "{log}");
                assert!(log.contains("proc=host"), "{log}");
                assert!(log.contains("count=2 healthy=true"), "{log:?}");
                assert!(!log.contains('\u{1b}'), "{log:?}");
            } else if case == "host-json" {
                let log = std::fs::read_to_string(dir.join("thegn.log")).unwrap();
                let value: serde_json::Value = serde_json::from_str(log.trim()).unwrap();
                assert_eq!(value["msg"], "installed host json count=4");
                assert_eq!(value["proc"], "host");
            } else if case == "cli" {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(stderr.contains("installed cli stderr"), "{stderr}");
                assert!(stderr.contains("count=3 healthy=false"), "{stderr:?}");
                assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
            } else if case == "daemon-default" {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(!stderr.contains("daemon stays silent"), "{stderr}");
            } else if case == "serve-default" {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(stderr.contains("serve warning"), "{stderr}");
                assert!(stderr.contains("WARN"), "{stderr}");
                assert_eq!(stderr.matches("serve msg warning").count(), 1, "{stderr}");
                assert!(!stderr.contains("serve debug"), "{stderr}");
                assert!(!stderr.contains("serve info"), "{stderr}");
                assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
            } else if matches!(case, "serve-info" | "serve-env-filter" | "serve-env-level") {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(stderr.contains("serve info"), "case={case} {stderr}");
            } else if case == "serve-level" {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(stderr.contains("serve error"), "{stderr}");
                assert!(!stderr.contains("serve warning"), "{stderr}");
            } else if case == "serve-json-file" {
                let log = std::fs::read_to_string(dir.join("thegn-daemon.log")).unwrap();
                let stderr = String::from_utf8_lossy(&output.stderr);
                for text in [log.as_str(), stderr.as_ref()] {
                    let line = text
                        .lines()
                        .find(|line| line.contains("serve json"))
                        .unwrap_or_else(|| panic!("event missing from {text}"));
                    let value: serde_json::Value = serde_json::from_str(line).unwrap();
                    assert_eq!(value["level"], "WARN");
                    assert_eq!(value["proc"], "daemon");
                }
            } else if case == "serve-bad-file" {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(stderr.contains("could not open log file"), "{stderr}");
                assert!(stderr.contains("serve without its file"), "{stderr}");
            } else if case == "bad-file" {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(stderr.contains("could not open log file"), "{stderr}");
            } else if case == "contained" {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let (before, after) = stderr
                    .split_once("CONTAINED-DONE")
                    .unwrap_or_else(|| panic!("marker missing: {stderr}"));
                assert!(!before.contains("thegn crashed"), "{stderr}");
                assert!(after.contains("thegn crashed"), "{stderr}");
            } else if case == "panic" {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    !stderr.contains("panic-payload-secret-sentinel"),
                    "{stderr}"
                );
                assert!(!stderr.contains("panic-secret-sentinel"), "{stderr}");
                assert!(stderr.contains(crate::log_redact::REDACTED), "{stderr}");
                assert!(stderr.contains("TOKEN=***redacted***"), "{stderr}");
                assert!(stderr.contains("--token ***redacted*** safe"), "{stderr}");
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn install_filters_noisy_log_bridge_out_of_file_and_ring() {
        let dir = tmp("noisy-bridge");
        let output = run_install_child("noisy-bridge", &dir);
        assert!(
            output.status.success(),
            "status={} stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let log = std::fs::read_to_string(dir.join("thegn.log")).unwrap();
        assert!(!log.contains("bridged noisy warning"), "{log}");
        assert!(!log.contains("bridged ignore warning"), "{log}");
        assert!(!log.contains("bridged globset warning"), "{log}");
        assert!(log.contains("thegn::x warning"), "{log}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn install_child_case() {
        let Ok(case) = std::env::var("THEGN_LOG_TRACE_INSTALL_CASE") else {
            return;
        };
        let dir = PathBuf::from(std::env::var_os("THEGN_LOG_TRACE_TEST_DIR").unwrap());
        match case.as_str() {
            "ring" => {
                let audit_dir = dir.join("thegn-home");
                std::fs::create_dir_all(&audit_dir).unwrap();
                audit("isolated audit event secret=file:audit-secret-sentinel");
                let audit_log = std::fs::read_to_string(audit_dir.join("audit.log")).unwrap();
                assert!(audit_log.contains("isolated audit event"), "{audit_log}");
                assert!(!audit_log.contains("audit-secret-sentinel"), "{audit_log}");
                install(Role::Host, &LogConfig::default());
                assert!(!ready());
                tracing::warn!(target: "thegn::install-test", "ring-only warning");
                assert!(
                    diagnostics::ring_snapshot()
                        .iter()
                        .any(|line| line.contains("ring-only warning"))
                );
                reload_level(LogLevel::Debug);
            }
            "host-text" => {
                let cfg = LogConfig {
                    file: true,
                    dir: dir.to_string_lossy().into_owned(),
                    ..LogConfig::default()
                };
                install(Role::Host, &cfg);
                assert!(ready());
                tracing::warn!(target: "thegn::install-test", count = 2, healthy = true, "installed host text");
                reload_level(LogLevel::Trace);
                tracing::trace!(target: "thegn::install-test", "reloaded trace");
                // A second install exercises the idempotent try-init failure path.
                install(Role::Daemon, &cfg);
            }
            "host-config-dedup" => {
                let cfg = LogConfig {
                    file: true,
                    dir: dir.to_string_lossy().into_owned(),
                    ..LogConfig::default()
                };
                install(Role::Host, &cfg);
                let path = dir.join("runtime.toml");
                let body = "workspaces_dir = '/fixture'\n[network]\nmode = 'bad-mode'\n";
                std::fs::write(&path, body).unwrap();
                let load = || {
                    crate::config::Config::try_load_layered(
                        &crate::config::MapEnv(Default::default()),
                        &[],
                        Some(path.clone()),
                    )
                    .unwrap()
                };
                load();
                load();
                let log = std::fs::read_to_string(dir.join("thegn.log")).unwrap();
                assert_eq!(log.matches("unknown network mode").count(), 1);
                assert_eq!(log.matches("workspaces_dir").count(), 1);
                std::fs::write(&path, body.replace("bad-mode", "changed-mode")).unwrap();
                load();
                let log = std::fs::read_to_string(dir.join("thegn.log")).unwrap();
                assert_eq!(log.matches("unknown network mode").count(), 2);
                assert!(log.contains("changed-mode"));
            }
            "host-filter" | "host-filter-override" => {
                let cfg = LogConfig {
                    file: true,
                    dir: dir.to_string_lossy().into_owned(),
                    ..LogConfig::default()
                };
                install(Role::Host, &cfg);
                tracing::warn!(target: "log", "dependency before reload");
                tracing::warn!(target: "tokei::language::language_type", "tokei before reload");
                tracing::warn!(target: "thegn::install-test", "application before reload");
                let tokei_ring_before = diagnostics::ring_snapshot()
                    .iter()
                    .any(|line| line.contains("tokei before reload"));
                reload_level(LogLevel::Trace);
                tracing::warn!(target: "log", "dependency after reload");
                tracing::warn!(target: "tokei::language::language_type", "tokei after reload");
                tracing::warn!(target: "thegn::install-test", "application after reload");
                tracing::trace!(target: "thegn::install-test", "application trace after reload");
                let log = std::fs::read_to_string(dir.join("thegn.log")).unwrap();
                let explicit = case == "host-filter-override";
                assert!(!log.contains("dependency before reload"));
                assert!(!log.contains("dependency after reload"));
                assert!(!log.contains("tokei before reload"));
                assert!(!log.contains("tokei after reload"));
                assert!(!tokei_ring_before);
                assert!(
                    !diagnostics::ring_snapshot()
                        .iter()
                        .any(|line| line.contains("tokei after reload"))
                );
                assert!(
                    diagnostics::ring_snapshot()
                        .iter()
                        .any(|line| line.contains("application before reload"))
                );
                assert!(log.contains("application before reload"));
                assert!(log.contains("application after reload"));
                assert_eq!(log.contains("application trace after reload"), !explicit);
            }
            "noisy-bridge" => {
                let cfg = LogConfig {
                    file: true,
                    dir: dir.to_string_lossy().into_owned(),
                    ..LogConfig::default()
                };
                install(Role::Host, &cfg);
                log::warn!(target: "tokei", "bridged noisy warning");
                log::warn!(target: "ignore::walk", "bridged ignore warning");
                log::warn!(target: "globset::glob", "bridged globset warning");
                tracing::warn!(target: "thegn::x", "thegn::x warning");
                let snapshot = diagnostics::ring_snapshot();
                assert!(!snapshot.iter().any(|line| line.contains("bridged noisy")));
                assert!(!snapshot.iter().any(|line| line.contains("bridged ignore")));
                assert!(!snapshot.iter().any(|line| line.contains("bridged globset")));
                assert!(
                    snapshot
                        .iter()
                        .any(|line| line.contains("thegn::x warning"))
                );
            }
            "host-json" => {
                let cfg = LogConfig {
                    file: true,
                    dir: dir.to_string_lossy().into_owned(),
                    format: LogFormat::Json,
                    ..LogConfig::default()
                };
                install(Role::Host, &cfg);
                assert!(ready());
                tracing::error!(target: "thegn::install-test", count = 4, "installed host json");
            }
            "cli" => {
                install(Role::Cli, &LogConfig::default());
                assert!(ready());
                tracing::warn!(target: "thegn::install-test", count = 3, healthy = false, "installed cli stderr");
            }
            "daemon-default" => {
                install(Role::Daemon, &LogConfig::default());
                assert!(!ready());
                tracing::warn!(target: "thegn::install-test", "daemon stays silent");
            }
            "serve-default" => {
                install(Role::Serve, &serve_log_config(&LogConfig::default(), false));
                assert!(ready());
                tracing::debug!(target: "thegn::install-test", "serve debug");
                tracing::info!(target: "thegn::install-test", "serve info");
                tracing::warn!(target: "thegn::install-test", "serve warning");
                crate::msg::warn("serve msg warning");
            }
            "serve-level" => {
                let cfg = LogConfig {
                    level: LogLevel::Error,
                    ..LogConfig::default()
                };
                install(Role::Serve, &serve_log_config(&cfg, true));
                tracing::warn!(target: "thegn::install-test", "serve warning");
                tracing::error!(target: "thegn::install-test", "serve error");
            }
            "serve-info" | "serve-env-filter" | "serve-env-level" => {
                // Explicit `[log] level = "info"` (`serve-info`) or the
                // environment (`THEGN_LOG`, `THEGN_LOG_LEVEL`) beat the WARN default.
                let configured = case == "serve-info";
                install(
                    Role::Serve,
                    &serve_log_config(&LogConfig::default(), configured),
                );
                assert!(ready());
                tracing::info!(target: "thegn::install-test", "serve info");
            }
            "serve-json-file" => {
                let cfg = LogConfig {
                    file: true,
                    dir: dir.to_string_lossy().into_owned(),
                    format: LogFormat::Json,
                    ..LogConfig::default()
                };
                install(Role::Serve, &cfg);
                assert!(ready());
                tracing::warn!(target: "thegn::install-test", "serve json");
            }
            "serve-bad-file" => {
                let invalid_dir = dir.join("not-a-directory");
                std::fs::write(&invalid_dir, b"file").unwrap();
                let cfg = LogConfig {
                    file: true,
                    dir: invalid_dir.to_string_lossy().into_owned(),
                    ..LogConfig::default()
                };
                install(Role::Serve, &cfg);
                assert!(ready());
                tracing::warn!(target: "thegn::install-test", "serve without its file");
            }
            "bad-file" => {
                let invalid_dir = dir.join("not-a-directory");
                std::fs::write(&invalid_dir, b"file").unwrap();
                let cfg = LogConfig {
                    file: true,
                    dir: invalid_dir.to_string_lossy().into_owned(),
                    ..LogConfig::default()
                };
                install(Role::Host, &cfg);
                assert!(!ready());
            }
            "restore" => {
                let calls = Arc::new(AtomicUsize::new(0));
                let callback_calls = calls.clone();
                register_panic_restore(move || {
                    callback_calls.fetch_add(1, AtomicOrdering::SeqCst);
                });
                run_panic_restore_once();
                run_panic_restore_once();
                assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);

                clear_panic_restore();
                RESTORE_DONE.store(false, Ordering::SeqCst);
                run_panic_restore_once();
                assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);

                let callback_calls = calls.clone();
                register_panic_restore(move || {
                    callback_calls.fetch_add(1, AtomicOrdering::SeqCst);
                });
                run_panic_restore_once();
                assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);
                clear_panic_restore();
            }
            "poison" => {
                let cfg = LogConfig {
                    dir: dir.to_string_lossy().into_owned(),
                    ..LogConfig::default()
                };
                let mut sink = FileSink::open(&cfg, "poison.log").unwrap();
                let inner = sink.0.clone();
                let _ = std::thread::spawn(move || {
                    let _guard = inner.lock().unwrap();
                    panic!("poison the log mutex");
                })
                .join();
                assert_eq!(sink.write(b"x").unwrap_err().kind(), io::ErrorKind::Other);
                assert_eq!(sink.flush().unwrap_err().kind(), io::ErrorKind::Other);
            }
            "contained" => {
                install(
                    Role::Host,
                    &LogConfig {
                        file: true,
                        dir: dir.to_string_lossy().into_owned(),
                        ..LogConfig::default()
                    },
                );
                let restored = Arc::new(AtomicUsize::new(0));
                let restored_in_hook = restored.clone();
                register_panic_restore(move || {
                    restored_in_hook.fetch_add(1, AtomicOrdering::SeqCst);
                });
                install_panic_hook();
                let result: std::thread::Result<()> = contain_panic(|| {
                    panic!("contained TOKEN=panic-secret-sentinel");
                });
                assert!(result.is_err());
                assert_eq!(restored.load(AtomicOrdering::SeqCst), 0);
                assert!(!RESTORE_DONE.load(AtomicOrdering::SeqCst));
                let reports = diagnostics::list_reports();
                assert_eq!(reports.len(), 1, "{reports:?}");
                let report = std::fs::read_to_string(&reports[0]).unwrap();
                assert!(report.contains("contained: true"), "{report}");
                assert!(!report.contains("panic-secret-sentinel"), "{report}");
                eprintln!("CONTAINED-DONE");
                let real = std::panic::catch_unwind(|| {
                    panic!("real");
                });
                assert!(real.is_err());
                assert_eq!(restored.load(AtomicOrdering::SeqCst), 1);
                assert!(RESTORE_DONE.load(AtomicOrdering::SeqCst));
            }
            "panic" => {
                install(
                    Role::Host,
                    &LogConfig {
                        file: true,
                        dir: dir.to_string_lossy().into_owned(),
                        ..LogConfig::default()
                    },
                );
                let restored = Arc::new(AtomicUsize::new(0));
                let restored_in_hook = restored.clone();
                register_panic_restore(move || {
                    restored_in_hook.fetch_add(1, AtomicOrdering::SeqCst);
                });
                install_panic_hook();
                install_panic_hook();
                let result = std::thread::spawn(|| {
                    std::panic::panic_any("TOKEN=panic-payload-secret-sentinel");
                })
                .join();
                let worker_result = std::thread::spawn(|| {
                    panic!("failed\u{2003}TOKEN=panic-secret-sentinel");
                })
                .join();
                assert!(result.is_err());
                assert!(worker_result.is_err());
                assert_eq!(restored.load(AtomicOrdering::SeqCst), 0);
                let ui_result = std::panic::catch_unwind(|| {
                    panic!(
                        "failed\u{2003}TOKEN=panic-secret-sentinel --token panic-secret-sentinel safe"
                    );
                });
                assert!(ui_result.is_err());
                assert_eq!(restored.load(AtomicOrdering::SeqCst), 1);
                let crash_dir = diagnostics::crash_dir();
                let reports = diagnostics::list_reports();
                assert_eq!(
                    reports.len(),
                    3,
                    "non-string, worker, and UI panics should each be reported"
                );
                for path in &reports {
                    let report = std::fs::read_to_string(path).unwrap();
                    assert!(report.contains("***redacted***"), "{report}");
                    assert!(!report.contains("panic-secret-sentinel"), "{report}");
                }
                let log = std::fs::read_to_string(dir.join("thegn.log")).unwrap();
                assert!(!log.contains("panic-secret-sentinel"), "{log}");
                if let Some(mode) =
                    crate::fsperm::mode_bits(&crash_dir).expect("crash dir metadata")
                {
                    assert_eq!(mode, 0o700);
                }
                for path in &reports {
                    if let Some(mode) = crate::fsperm::mode_bits(path).expect("report metadata") {
                        assert_eq!(mode, 0o600);
                    }
                }
            }
            other => panic!("unknown install child case: {other}"),
        }
    }
}
