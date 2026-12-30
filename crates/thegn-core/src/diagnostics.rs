//! Crash capture and process identity — the always-on, zero-I/O half of the
//! diagnostics story.
//!
//! Two things live here, both free at idle:
//!
//! * **Process identity** — a per-process run id (short, sortable) and a
//!   process-kind discriminator (`host`/`daemon`/`cli`) that `log_trace` stamps
//!   on every log line so a session can be correlated across the compositor's
//!   and the daemon's files.
//! * **The always-on ring + crash reports** — a fixed-size in-memory ring of
//!   WARN-and-above events (fed by the minimal `log_trace` ring layer) that
//!   performs no I/O until a crash or a debug bundle reads it, plus the
//!   best-effort crash-report writer the panic hook calls. The report writer is
//!   pure formatting (unit-tested) over a snapshot; only the final write touches
//!   disk.

use crate::log::buffer::LogBuffer;
use crate::log::parser::{LogLevel, ParsedLog};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

/// Which thegn process emitted a line / produced a crash report.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProcKind {
    Host,
    Daemon,
    Cli,
}

impl ProcKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ProcKind::Host => "host",
            ProcKind::Daemon => "daemon",
            ProcKind::Cli => "cli",
        }
    }
}

static RUN_ID: OnceLock<String> = OnceLock::new();
static PROC_KIND: OnceLock<ProcKind> = OnceLock::new();

/// This process's run id — minted once, lazily. Short and roughly sortable:
/// base-36 seconds-since-epoch followed by the base-36 pid, so files/lines sort
/// by start time and stay unique per process (`hx7f3a`-shaped).
pub fn run_id() -> &'static str {
    RUN_ID.get_or_init(mint_run_id).as_str()
}

fn mint_run_id() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    format!("{}{}", to_base36(secs), to_base36(pid))
}

fn to_base36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut buf = Vec::new();
    while n > 0 {
        buf.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_default()
}

/// Record which kind of process this is (host/daemon/cli). Called once at
/// startup, before the subscriber is installed.
pub fn set_proc_kind(kind: ProcKind) {
    let _ = PROC_KIND.set(kind); // best-effort: first-set-wins: later calls are ignored by design
}

/// This process's kind. Defaults to `Cli` if never set (a plain verb).
pub fn proc_kind() -> ProcKind {
    *PROC_KIND.get().unwrap_or(&ProcKind::Cli)
}

pub fn proc_kind_str() -> &'static str {
    proc_kind().as_str()
}

// ---------------------------------------------------------------------------
// Build/version identity — the host registers the full block (channel, git sha,
// build time); a process that never registers (a unit test) falls back to the
// crate version + platform constants.
// ---------------------------------------------------------------------------

/// Version/channel/build identity for the crash report and `doctor`.
#[derive(Clone, Debug)]
pub struct Identity {
    pub version: String,
    pub channel: String,
    /// Git sha and/or build time, when embedded at build time.
    pub build: Option<String>,
    pub os: String,
    pub arch: String,
}

impl Default for Identity {
    fn default() -> Self {
        Identity {
            version: env!("CARGO_PKG_VERSION").to_string(),
            channel: "unknown".to_string(),
            build: None,
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
        }
    }
}

static IDENTITY: OnceLock<Identity> = OnceLock::new();

/// Register the installation identity (host does this at startup).
pub fn set_identity(id: Identity) {
    let _ = IDENTITY.set(id); // best-effort: first-set-wins: later calls are ignored by design
}

/// The registered identity, or a crate-version fallback.
pub fn identity() -> Identity {
    IDENTITY.get().cloned().unwrap_or_default()
}

// ---------------------------------------------------------------------------
// The always-on WARN+ ring. No I/O until snapshotted by a crash report/bundle.
// ---------------------------------------------------------------------------

/// Default ring capacity (events) when the host does not configure one.
pub const DEFAULT_RING_CAPACITY: usize = 256;

static RING: OnceLock<Mutex<LogBuffer>> = OnceLock::new();
static RING_CAP: AtomicUsize = AtomicUsize::new(DEFAULT_RING_CAPACITY);

/// Set the ring capacity. Must be called before the first event is captured
/// (i.e. before the subscriber is installed); ignored afterward.
pub fn set_ring_capacity(cap: usize) {
    RING_CAP.store(cap.max(1), Ordering::SeqCst);
}

fn ring() -> &'static Mutex<LogBuffer> {
    RING.get_or_init(|| Mutex::new(LogBuffer::new(RING_CAP.load(Ordering::SeqCst))))
}

/// Push a captured event into the ring. Best-effort and non-blocking: a
/// contended or poisoned lock drops the event rather than stalling the emitter
/// (which may be the panic hook holding no locks it must not re-take).
pub fn ring_push(event: ParsedLog) {
    if let Ok(mut g) = ring().try_lock() {
        g.push_parsed(event);
    }
}

/// Snapshot the ring's contents as rendered lines (oldest first). Best-effort:
/// a contended lock yields an empty tail rather than blocking the crash writer.
pub fn ring_snapshot() -> Vec<String> {
    match ring().try_lock() {
        Ok(g) => g.iter().map(render_ring_line).collect(),
        Err(_) => Vec::new(),
    }
}

fn render_ring_line(p: &ParsedLog) -> String {
    if p.original.is_empty() {
        format!("{}  {:?}  {}", p.timestamp, p.level, p.message)
    } else {
        p.original.clone()
    }
}

// ---------------------------------------------------------------------------
// Crash reports.
// ---------------------------------------------------------------------------

/// The crash directory (`$XDG_STATE_HOME/thegn/crash`).
pub fn crash_dir() -> PathBuf {
    crate::util::xdg_state_home().join("thegn/crash")
}

/// Default number of crash reports to retain.
pub const DEFAULT_CRASH_RETENTION: usize = 10;

static CRASH_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
static CRASH_RETENTION: AtomicUsize = AtomicUsize::new(DEFAULT_CRASH_RETENTION);

/// Per-process crash-report dedup (THE-4162): one full report per panic site
/// and payload, so a panic loop cannot evict the report of its root cause.
#[derive(Default)]
struct PanicDedup {
    /// Dedup key -> (report path, occurrences so far).
    seen: std::collections::HashMap<String, (PathBuf, u64)>,
    /// Basename of this run's first report; pruning never removes it.
    first: Option<String>,
}

static PANIC_DEDUP: OnceLock<Mutex<PanicDedup>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static REPORT_PERMISSION_FAILURE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static REPORT_WRITE_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn restrict_report_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if REPORT_PERMISSION_FAILURE.get() == Some(true) {
        return Err(std::io::Error::other("injected directory privacy failure"));
    }
    crate::fsperm::restrict_dir_to_owner(dir)
}

fn restrict_report_file(path: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if REPORT_PERMISSION_FAILURE.get() == Some(false) {
        return Err(std::io::Error::other("injected file privacy failure"));
    }
    crate::fsperm::restrict_to_owner(path)
}

/// Configure crash reporting from `[diagnostics]` (host, at startup). `enabled`
/// off makes the panic hook skip the report file entirely; `retain` bounds the
/// crash dir.
pub fn configure_crash(enabled: bool, retain: usize) {
    CRASH_ENABLED.store(enabled, Ordering::SeqCst);
    CRASH_RETENTION.store(retain.max(1), Ordering::SeqCst);
}

pub fn crash_enabled() -> bool {
    CRASH_ENABLED.load(Ordering::SeqCst)
}

pub fn crash_retention() -> usize {
    CRASH_RETENTION.load(Ordering::SeqCst)
}

/// Assemble and write a crash report for the current panic. Called by the panic
/// hook. Captures a backtrace regardless of `RUST_BACKTRACE`, the ring tail, and
/// the installation identity. A repeat of a panic already reported by this
/// process (same location and payload, any thread) skips all of that: it is
/// counted in the existing report, whose path is returned. Never panics; returns
/// the report path or `None`.
pub fn report_panic(panic_line: &str, contained: bool) -> Option<PathBuf> {
    if !crash_enabled() {
        return None;
    }
    let dedup = PANIC_DEDUP.get_or_init(Default::default);
    report_panic_in_with_contained(
        &crash_dir(),
        panic_line,
        crash_retention(),
        dedup,
        contained,
    )
}

/// Dedup key for a `thread '<name>' panicked at <loc>:\n<payload>` line:
/// everything after the marker, so one site hit from different threads (tokio
/// workers) collapses. The whole line when the marker is absent.
fn panic_dedup_key(panic_line: &str) -> &str {
    panic_line
        .split_once(" panicked at ")
        .map_or(panic_line, |(_, rest)| rest)
}

fn panic_dedup_key_owned(panic_line: &str) -> String {
    use std::hash::{Hash, Hasher};
    let detail = panic_dedup_key(panic_line);
    let mut parts = detail.splitn(2, ":\n");
    let location = parts.next().unwrap_or("");
    let payload = parts.next().unwrap_or("");
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    payload.hash(&mut hasher);
    format!("{location}:{:016x}", hasher.finish())
}

/// Dir- and state-explicit core of [`report_panic`].
#[cfg(test)]
fn report_panic_in(
    dir: &Path,
    panic_line: &str,
    retain: usize,
    dedup: &Mutex<PanicDedup>,
) -> Option<PathBuf> {
    report_panic_in_with_contained(dir, panic_line, retain, dedup, false)
}

fn report_panic_in_with_contained(
    dir: &Path,
    panic_line: &str,
    retain: usize,
    dedup: &Mutex<PanicDedup>,
    contained: bool,
) -> Option<PathBuf> {
    // Held for the whole call so concurrent identical panics cannot both write.
    let mut dedup = dedup
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = panic_dedup_key_owned(panic_line);
    if let Some((path, count)) = dedup.seen.get_mut(&key) {
        *count += 1;
        let path = path.clone();
        match append_repeat(&path, *count) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Deleted or pruned since: report this occurrence in full.
                dedup.seen.remove(&key);
                if dedup.first.as_deref() == path.file_name().and_then(|n| n.to_str()) {
                    dedup.first = None;
                }
            }
            Ok(()) => return Some(path),
            Err(_) => return None,
        }
    }
    let thread = std::thread::current()
        .name()
        .unwrap_or("<unnamed>")
        .to_string();
    let report = CrashReport {
        identity: identity(),
        run_id: run_id().to_string(),
        proc_kind: proc_kind(),
        thread: crate::log_redact::redact_text_line(&thread),
        panic_line: panic_line.to_string(),
        backtrace: std::backtrace::Backtrace::force_capture().to_string(),
        ring_tail: ring_snapshot(),
        contained,
    };
    let path = write_crash_report_at(
        dir,
        &report,
        retain,
        chrono::Utc::now(),
        dedup.first.as_deref(),
    )?;
    dedup.seen.insert(key, (path.clone(), 1));
    if dedup.first.is_none() {
        dedup.first = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string);
    }
    Some(path)
}

/// Note occurrence `count` at the end of an existing report. The file is opened
/// every time, so a report that is gone is always noticed. Never creates it.
fn append_repeat(path: &Path, count: u64) -> std::io::Result<()> {
    let mut file = crate::fsperm::open_existing_log_append(path)?;
    let at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ");
    file.write_all(format!("repeat: occurrence {count} at {at}\n").as_bytes())?;
    Ok(())
}

/// A fully-formed crash report, pure over its inputs so [`CrashReport::render`]
/// is unit-testable without touching disk.
#[derive(Clone, Debug)]
pub struct CrashReport {
    pub identity: Identity,
    pub run_id: String,
    pub proc_kind: ProcKind,
    pub thread: String,
    /// The `thread '…' panicked at …` line (same shape the default hook prints).
    pub panic_line: String,
    pub backtrace: String,
    pub ring_tail: Vec<String>,
    /// The panic was caught by `log_trace::contain_panic` and the process carried on.
    pub contained: bool,
}

impl CrashReport {
    /// Render the report body — deterministic given its fields.
    pub fn render(&self) -> String {
        let id = &self.identity;
        let mut s = String::new();
        s.push_str("thegn crash report\n");
        s.push_str("==================\n");
        writeln!(s, "version:   {}", id.version).expect("writing to String cannot fail");
        writeln!(s, "channel:   {}", id.channel).expect("writing to String cannot fail");
        writeln!(
            s,
            "build:     {}",
            id.build.as_deref().unwrap_or("(unknown)")
        )
        .expect("writing to String cannot fail");
        writeln!(s, "os/arch:   {}/{}", id.os, id.arch).expect("writing to String cannot fail");
        writeln!(s, "process:   {}", self.proc_kind.as_str())
            .expect("writing to String cannot fail");
        writeln!(s, "run:       {}", self.run_id).expect("writing to String cannot fail");
        let thread = crate::log_redact::redact_text_line(&self.thread);
        writeln!(s, "thread:    {thread}").expect("writing to String cannot fail");
        if self.contained {
            s.push_str("contained: true\n");
        }
        s.push('\n');
        let panic_line = crate::log_redact::redact_text(&self.panic_line);
        s.push_str(&panic_line);
        if !panic_line.ends_with('\n') {
            s.push('\n');
        }
        s.push_str("\nbacktrace:\n");
        let backtrace = crate::log_redact::redact_text(&self.backtrace);
        s.push_str(&backtrace);
        if !backtrace.ends_with('\n') {
            s.push('\n');
        }
        s.push_str("\nrecent warnings (ring tail):\n");
        if self.ring_tail.is_empty() {
            s.push_str("(none)\n");
        } else {
            for line in &self.ring_tail {
                s.push_str(&crate::log_redact::redact_text(line));
                s.push('\n');
            }
        }
        s
    }

    /// The report file's base name: `<UTC-ts>-<run_id>.txt`, sortable by time.
    pub fn file_name(&self, now: chrono::DateTime<chrono::Utc>) -> String {
        format!("{}-{}.txt", now.format("%Y%m%dT%H%M%S%3f"), self.run_id)
    }
}

/// Write `report` to the crash dir, prune to `retain`, and return the path
/// written. Never panics; a failure to create the directory or write the file
/// returns `None`.
///
/// **Permissions contract** — what is actually guaranteed, in order:
///
/// The crash directory and empty report file are restricted to the owner
/// before any report content is written. If either privacy step fails, no
/// report body is persisted.
pub fn write_crash_report(report: &CrashReport, retain: usize) -> Option<PathBuf> {
    write_crash_report_to_dir(&crash_dir(), report, retain)
}

/// Dir-explicit core used by tests without changing process environment.
fn write_crash_report_to_dir(dir: &Path, report: &CrashReport, retain: usize) -> Option<PathBuf> {
    write_crash_report_at(dir, report, retain, chrono::Utc::now(), None)
}

/// How many `-<n>` suffixed names to try when the timestamped report name is
/// already taken (concurrent panics within one millisecond).
const REPORT_NAME_ATTEMPTS: usize = 16;

/// Write core with an explicit timestamp, so tests can force name collisions.
/// Retention never prunes the report named `protect`.
fn write_crash_report_at(
    dir: &Path,
    report: &CrashReport,
    retain: usize,
    now: chrono::DateTime<chrono::Utc>,
    protect: Option<&str>,
) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    if !std::fs::symlink_metadata(dir)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
    {
        return None;
    }
    restrict_report_dir(dir).ok()?;
    let base = report.file_name(now);
    let first_suffix = next_report_suffix(dir, &base);
    let mut created = None;
    for offset in 0..REPORT_NAME_ATTEMPTS {
        let suffix = first_suffix.checked_add(offset)?;
        let path = dir.join(suffixed_report_name(&base, suffix));
        match create_report_file(&path) {
            Ok(file) => {
                created = Some((path, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    let (path, mut report_file) = created?;
    if restrict_report_file(&path).is_err() {
        drop(report_file);
        let _ = std::fs::remove_file(&path); // best-effort: cleanup: never persist a report that is not owner-only
        return None;
    }
    if write_report_body(&mut report_file, report.render().as_bytes()).is_err() {
        drop(report_file);
        let _ = std::fs::remove_file(&path); // best-effort: cleanup: a truncated report must not count as a real one
        return None;
    }
    let created_name = path.file_name().and_then(|name| name.to_str());
    prune_reports(dir, retain.max(1), protect, created_name);
    Some(path)
}

/// `base` for the first attempt, then `<stem>-<n>.txt` for collision retries.
fn suffixed_report_name(base: &str, n: usize) -> String {
    if n == 0 {
        return base.to_string();
    }
    let stem = base.strip_suffix(".txt").unwrap_or(base);
    format!("{stem}-{n}.txt")
}

/// Continue after the latest name already allocated for this timestamp.
/// This preserves write order when retention has removed the base name.
fn next_report_suffix(dir: &Path, base: &str) -> usize {
    report_names(dir)
        .iter()
        .filter_map(|name| report_suffix_for_base(name, base))
        .max()
        .map_or(0, |suffix| suffix.saturating_add(1))
}

fn report_suffix_for_base(name: &str, base: &str) -> Option<usize> {
    if name == base {
        return Some(0);
    }
    let stem = base.strip_suffix(".txt")?;
    let suffix = name
        .strip_prefix(stem)?
        .strip_prefix('-')?
        .strip_suffix(".txt")?;
    suffix.parse().ok()
}

/// Sort reports chronologically, using numeric retry suffixes within a
/// timestamp collision group.
fn compare_report_names(left: &str, right: &str) -> std::cmp::Ordering {
    fn order_key(name: &str) -> (&str, usize) {
        let stem = name.strip_suffix(".txt").unwrap_or(name);
        let Some((base, suffix)) = stem.rsplit_once('-') else {
            return (stem, 0);
        };
        let timestamp = base.get(..18);
        let valid_timestamp = timestamp.is_some_and(|stamp| {
            let bytes = stamp.as_bytes();
            bytes.len() == 18
                && bytes[..8].iter().all(u8::is_ascii_digit)
                && bytes[8] == b'T'
                && bytes[9..].iter().all(u8::is_ascii_digit)
                && base.as_bytes().get(18) == Some(&b'-')
        });
        if valid_timestamp && let Ok(suffix) = suffix.parse() {
            return (base, suffix);
        }
        (stem, 0)
    }

    let (left_base, left_suffix) = order_key(left);
    let (right_base, right_suffix) = order_key(right);
    left_base
        .cmp(right_base)
        .then_with(|| left_suffix.cmp(&right_suffix))
        .then_with(|| left.cmp(right))
}

fn write_report_body(file: &mut std::fs::File, body: &[u8]) -> std::io::Result<()> {
    #[cfg(test)]
    if REPORT_WRITE_FAILURE.get() {
        return Err(std::io::Error::other("injected report write failure"));
    }
    file.write_all(body)
}

/// Create an empty report without following or overwriting an existing path.
fn create_report_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// List report file names (basenames) in `dir`, newest last (chronological order).
fn report_names(dir: &Path) -> Vec<String> {
    if !std::fs::symlink_metadata(dir)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
    {
        return Vec::new();
    }
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".txt"))
        .filter(|n| {
            std::fs::symlink_metadata(dir.join(n))
                .map(|m| m.file_type().is_file())
                .unwrap_or(false)
        })
        .collect();
    names.sort_by(|left, right| compare_report_names(left, right));
    names
}

/// Which report basenames to prune to retain the newest `keep` (pure).
pub fn reports_to_prune(names: Vec<String>, keep: usize) -> Vec<String> {
    reports_to_prune_protecting(names, keep, None)
}

/// Like [`reports_to_prune`], but never prunes `protect`, which takes one of the
/// `keep` places when present. The newest other report is always kept too, so a
/// limit of 1 keeps two files: the protected report must not cost the caller the
/// one it just wrote.
pub fn reports_to_prune_protecting(
    mut names: Vec<String>,
    keep: usize,
    protect: Option<&str>,
) -> Vec<String> {
    let total = names.len();
    names.retain(|name| Some(name.as_str()) != protect);
    let keep = if names.len() < total {
        keep.saturating_sub(1).max(1)
    } else {
        keep
    };
    names.sort_by(|left, right| compare_report_names(left, right));
    let cut = names.len().saturating_sub(keep);
    names.truncate(cut);
    names
}

/// Remove all but the newest `keep` reports (and their `.ack` markers), sparing
/// `protect` and the just-written `created` (which sorts below older reports when
/// the clock went back).
fn prune_reports(dir: &Path, keep: usize, protect: Option<&str>, created: Option<&str>) {
    for name in reports_to_prune_protecting(report_names(dir), keep, protect) {
        if Some(name.as_str()) == created {
            continue;
        }
        let _ = std::fs::remove_file(dir.join(&name)); // best-effort: cleanup: crash-notice dismissal
        let _ = std::fs::remove_file(dir.join(format!("{name}.ack"))); // best-effort: cleanup: crash-notice dismissal
    }
}

// ---------------------------------------------------------------------------
// Unacknowledged-crash detection (marker-file scheme, no DB).
// ---------------------------------------------------------------------------

/// Report basenames in `names` that have no acknowledgement marker in
/// `ack_names` (pure). A report `X.txt` is acknowledged by a sibling `X.txt.ack`.
pub fn unacknowledged(names: &[String], ack_names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|n| n.ends_with(".txt"))
        .filter(|n| !ack_names.iter().any(|a| a == &format!("{n}.ack")))
        .cloned()
        .collect()
}

/// Paths of crash reports not yet acknowledged (best-effort; empty if the dir is
/// absent). Newest last.
pub fn unacknowledged_reports() -> Vec<PathBuf> {
    let dir = crash_dir();
    if !std::fs::symlink_metadata(&dir)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
    {
        return Vec::new();
    }
    let entries: Vec<String> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    let acks: Vec<String> = entries
        .iter()
        .filter(|n| n.ends_with(".ack"))
        .cloned()
        .collect();
    let reports = report_names(&dir);
    unacknowledged(&reports, &acks)
        .into_iter()
        .map(|n| dir.join(n))
        .collect()
}

/// Mark a crash report acknowledged so it is not surfaced again (writes an empty
/// `<report>.ack` sibling). Best-effort. The marker is created exclusively, so
/// an existing path (including a symlink) is never followed or truncated; an
/// already-present marker counts as acknowledged.
pub fn acknowledge(report: &Path) {
    let mut ack = report.as_os_str().to_os_string();
    ack.push(".ack");
    let _ = create_ack_marker(Path::new(&ack)); // best-effort: best-effort ack marker: absence just re-notifies
}

fn create_ack_marker(path: &Path) -> std::io::Result<()> {
    match create_report_file(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// All retained crash reports, newest last (for `doctor` / bundle).
pub fn list_reports() -> Vec<PathBuf> {
    let dir = crash_dir();
    report_names(&dir)
        .into_iter()
        .map(|n| dir.join(n))
        .collect()
}

/// Map a `tracing` level to the parser's `LogLevel` (for ring capture).
pub fn tracing_level_to_parser(level: &tracing::Level) -> LogLevel {
    match *level {
        tracing::Level::ERROR => LogLevel::Error,
        tracing::Level::WARN => LogLevel::Warn,
        tracing::Level::INFO => LogLevel::Info,
        tracing::Level::DEBUG => LogLevel::Debug,
        tracing::Level::TRACE => LogLevel::Trace,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_dir_follows_thegn_state_dir_over_xdg_state_home() {
        let dev = tempfile::tempdir().unwrap();
        let dev_str = dev.path().to_str().unwrap().to_owned();
        let _state = crate::testenv::IsolatedState::with_env(&[(
            crate::util::THEGN_STATE_DIR_ENV,
            dev_str.as_str(),
        )]);
        assert_eq!(crash_dir(), dev.path().join("thegn/crash"));
    }

    fn sample_identity() -> Identity {
        Identity {
            version: "9.9.9".into(),
            channel: "dev".into(),
            build: Some("abc1234".into()),
            os: "linux".into(),
            arch: "x86_64".into(),
        }
    }

    fn sample_report() -> CrashReport {
        CrashReport {
            identity: sample_identity(),
            run_id: "hx7f3a".into(),
            proc_kind: ProcKind::Host,
            thread: "main".into(),
            panic_line: "thread 'main' panicked at src/x.rs:1:1:\nboom".into(),
            backtrace: "0: frame_a\n1: frame_b".into(),
            ring_tail: vec![
                "2026-01-01T00:00:00  WARN  thegn::x  something odd".into(),
                "2026-01-01T00:00:01  ERROR thegn::y  it broke".into(),
            ],
            contained: false,
        }
    }

    #[test]
    fn render_tags_contained_reports() {
        let mut r = sample_report();
        assert!(!r.render().contains("contained: true"));
        r.contained = true;
        assert!(r.render().contains("contained: true\n"));
    }

    #[test]
    fn run_id_is_stable_and_nonempty() {
        let a = run_id();
        let b = run_id();
        assert_eq!(a, b);
        assert!(!a.is_empty());
    }

    #[test]
    fn base36_roundtrips_shape() {
        assert_eq!(to_base36(0), "0");
        assert_eq!(to_base36(35), "z");
        assert_eq!(to_base36(36), "10");
    }

    #[test]
    fn proc_kind_strings() {
        assert_eq!(ProcKind::Host.as_str(), "host");
        assert_eq!(ProcKind::Daemon.as_str(), "daemon");
        assert_eq!(ProcKind::Cli.as_str(), "cli");
    }

    #[test]
    fn render_contains_all_sections() {
        let r = sample_report();
        let out = r.render();
        assert!(out.contains("version:   9.9.9"));
        assert!(out.contains("channel:   dev"));
        assert!(out.contains("build:     abc1234"));
        assert!(out.contains("os/arch:   linux/x86_64"));
        assert!(out.contains("process:   host"));
        assert!(out.contains("run:       hx7f3a"));
        assert!(out.contains("thread:    main"));
        assert!(out.contains("panicked at src/x.rs"));
        assert!(out.contains("backtrace:"));
        assert!(out.contains("frame_a"));
        assert!(out.contains("recent warnings (ring tail):"));
        assert!(out.contains("it broke"));
    }

    #[test]
    fn render_handles_empty_ring() {
        let mut r = sample_report();
        r.ring_tail.clear();
        assert!(r.render().contains("(none)"));
    }

    #[test]
    fn render_redacts_panic_and_ring_text() {
        let mut r = sample_report();
        r.panic_line = "panic: --token panic-secret safe".into();
        r.ring_tail = vec!["WARN TOKEN=ring-secret safe".into()];

        let out = r.render();
        assert!(!out.contains("panic-secret"));
        assert!(!out.contains("ring-secret"));
        assert!(out.contains("--token ***redacted*** safe"));
        assert!(out.contains("TOKEN=***redacted*** safe"));
    }

    #[test]
    fn render_redacts_backtrace_text() {
        let mut r = sample_report();
        r.backtrace = concat!(
            "0: frame TOKEN=backtrace-token-sentinel\n",
            "1: https://user:backtrace-url-sentinel@build-host-1.example/path",
        )
        .into();

        let out = r.render();
        assert!(!out.contains("backtrace-token-sentinel"), "{out}");
        assert!(!out.contains("backtrace-url-sentinel"), "{out}");
        assert!(out.contains("TOKEN=***redacted***"), "{out}");
        assert!(
            out.contains("https://***redacted***@build-host-1.example/path"),
            "{out}"
        );
    }

    #[test]
    fn render_redacts_url_userinfo_and_multiline_ssh_keys() {
        let mut r = sample_report();
        r.panic_line = concat!(
            "panic at https://user:crash-url-sentinel@build-host-1.example/path\n",
            "-----BEGIN OPENSSH PRIVATE KEY-----\n",
            "crash-ssh-sentinel\n",
            "-----END OPENSSH PRIVATE KEY-----",
        )
        .into();

        let rendered = r.render();
        assert!(!rendered.contains("crash-url-sentinel"), "{rendered}");
        assert!(!rendered.contains("crash-ssh-sentinel"), "{rendered}");
        assert!(rendered.contains("https://***redacted***@build-host-1.example/path"));
    }

    #[test]
    fn render_redacts_thread_name() {
        let mut r = sample_report();
        r.thread = "worker TOKEN=panic-secret-sentinel".into();
        let out = r.render();
        assert!(
            out.contains("thread:    worker TOKEN=***redacted***"),
            "{out}"
        );
        assert!(!out.contains("panic-secret-sentinel"), "{out}");
    }

    #[test]
    fn file_name_is_timestamped_and_sortable() {
        let r = sample_report();
        let ts = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let name = r.file_name(ts);
        assert!(name.starts_with("20260102T030405"));
        assert!(name.ends_with("-hx7f3a.txt"));
    }

    #[test]
    fn prune_keeps_newest() {
        let names = vec![
            "20260101T000001000-a.txt".to_string(),
            "20260101T000002000-b.txt".to_string(),
            "20260101T000003000-c.txt".to_string(),
        ];
        let prune = reports_to_prune(names, 2);
        assert_eq!(prune, vec!["20260101T000001000-a.txt".to_string()]);
    }

    #[test]
    fn collision_suffixes_sort_numerically_for_pruning() {
        let names = vec![
            "20260102T030405000-hx7f3a-10.txt".to_string(),
            "20260102T030405000-hx7f3a.txt".to_string(),
            "20260102T030405000-hx7f3a-2.txt".to_string(),
        ];
        assert_eq!(
            reports_to_prune(names, 1),
            vec![
                "20260102T030405000-hx7f3a.txt".to_string(),
                "20260102T030405000-hx7f3a-2.txt".to_string(),
            ]
        );
    }

    #[test]
    fn prune_noop_when_under_limit() {
        let names = vec!["a.txt".to_string(), "b.txt".to_string()];
        assert!(reports_to_prune(names, 10).is_empty());
    }

    #[test]
    fn unacknowledged_filters_acked() {
        let reports = vec!["r1.txt".to_string(), "r2.txt".to_string()];
        let acks = vec!["r1.txt.ack".to_string()];
        let out = unacknowledged(&reports, &acks);
        assert_eq!(out, vec!["r2.txt".to_string()]);
    }

    /// The 0700/0600 guarantee is a contract, not a hope: assert the modes the
    /// doc comment promises, and that a healthy write carries no degraded note.
    #[test]
    fn crash_report_is_written_owner_only_with_no_degraded_note() {
        let dir = std::env::temp_dir().join(format!(
            "tg-crash-perm-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        let path = write_crash_report_to_dir(&dir, &sample_report(), 5).expect("report written");

        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("thegn crash report"));
        assert!(
            !body.contains("! degraded:"),
            "a healthy write must not claim degradation: {body}"
        );
        if let Some(mode) = crate::fsperm::mode_bits(&dir).expect("crash dir metadata") {
            assert_eq!(mode, 0o700, "crash dir must be owner-only");
        }
        if let Some(mode) = crate::fsperm::mode_bits(&path).expect("report metadata") {
            assert_eq!(mode, 0o600, "crash report must be owner-only");
        }
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn report_write_stops_when_owner_only_setup_fails() {
        let dir =
            std::env::temp_dir().join(format!("tg-crash-private-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for fail_directory in [true, false] {
            REPORT_PERMISSION_FAILURE.set(Some(fail_directory));
            assert!(write_crash_report_to_dir(&dir, &sample_report(), 5).is_none());
            REPORT_PERMISSION_FAILURE.set(None);
            let files = std::fs::read_dir(&dir)
                .expect("crash directory exists")
                .collect::<Result<Vec<_>, _>>()
                .expect("directory entries readable");
            assert!(files.is_empty(), "report content survived privacy failure");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "tg-crash-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// Two panics in the same millisecond share a timestamped name; the second
    /// report must land under a suffixed name instead of being dropped.
    #[test]
    fn same_millisecond_reports_are_both_kept() {
        let dir = scratch_dir("same-ms");
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        let now = chrono::Utc::now();
        let first =
            write_crash_report_at(&dir, &sample_report(), 5, now, None).expect("first report");
        let second = write_crash_report_at(&dir, &sample_report(), 5, now, None)
            .expect("second report kept");
        assert_ne!(first, second);
        assert_eq!(report_names(&dir).len(), 2);
        let body = std::fs::read_to_string(&second).unwrap();
        assert!(body.contains("thegn crash report"));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    /// Retention must keep the latest collision report, and later writes must
    /// continue after suffixes removed by pruning rather than reusing the base.
    #[test]
    fn same_millisecond_reports_keep_latest_at_retention_one() {
        let dir = scratch_dir("same-ms-retain-one");
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        let first =
            write_crash_report_at(&dir, &sample_report(), 1, now, None).expect("first report");
        assert!(first.exists(), "first returned report must survive pruning");
        assert_eq!(
            first.file_name().unwrap().to_str().unwrap(),
            "20260102T030405000-hx7f3a.txt"
        );

        let second =
            write_crash_report_at(&dir, &sample_report(), 1, now, None).expect("second report");
        assert!(
            second.exists(),
            "second returned report must survive pruning"
        );
        assert_eq!(
            second.file_name().unwrap().to_str().unwrap(),
            "20260102T030405000-hx7f3a-1.txt"
        );

        let third =
            write_crash_report_at(&dir, &sample_report(), 1, now, None).expect("third report");
        assert!(third.exists(), "third returned report must survive pruning");
        assert_eq!(
            third.file_name().unwrap().to_str().unwrap(),
            "20260102T030405000-hx7f3a-2.txt"
        );
        assert_eq!(
            report_names(&dir),
            vec!["20260102T030405000-hx7f3a-2.txt".to_string()]
        );

        // The clock went back: the returned report sorts oldest but still survives.
        let earlier = now - chrono::Duration::seconds(1);
        let fourth = write_crash_report_at(&dir, &sample_report(), 1, earlier, None)
            .expect("report from before the clock change");
        assert!(
            fourth.exists(),
            "fourth returned report must survive pruning"
        );

        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn suffixed_report_names_stay_reports() {
        assert_eq!(suffixed_report_name("a-run.txt", 0), "a-run.txt");
        assert_eq!(suffixed_report_name("a-run.txt", 3), "a-run-3.txt");
    }

    /// A body write that fails after the file was created must not leave an
    /// empty report for `list_reports`/retention to count.
    #[test]
    fn failed_report_write_leaves_no_partial_file() {
        let dir = scratch_dir("write-fail");
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        REPORT_WRITE_FAILURE.set(true);
        let written = write_crash_report_to_dir(&dir, &sample_report(), 5);
        REPORT_WRITE_FAILURE.set(false);
        assert!(written.is_none());
        let files = std::fs::read_dir(&dir)
            .expect("crash directory exists")
            .collect::<Result<Vec<_>, _>>()
            .expect("directory entries readable");
        assert!(files.is_empty(), "partial report survived write failure");
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    /// `acknowledge` must not follow a pre-existing `.ack` symlink and truncate
    /// its target; the existing marker still counts as acknowledged.
    #[test]
    fn acknowledge_does_not_follow_existing_symlink() {
        let dir = scratch_dir("ack-link");
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(&dir).unwrap();
        let report = dir.join("report.txt");
        std::fs::write(&report, b"x").unwrap();
        let target = dir.join("target");
        std::fs::write(&target, b"must remain unchanged").unwrap();
        let linked_path = dir.join("report.txt.ack");
        match crate::fsperm::create_symlink(&target, &linked_path, false) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                tracing::warn!(%error, "skipping symlink acknowledgement regression");
                let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
                return;
            }
            Err(error) => panic!("could not create acknowledgement symlink fixture: {error}"),
        }

        acknowledge(&report);
        assert_eq!(std::fs::read(&target).unwrap(), b"must remain unchanged");
        assert!(create_ack_marker(&dir.join("report.txt.ack")).is_ok());

        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    const LOOPING_PANIC: &str =
        "thread 'tokio-runtime-worker' panicked at src/a.rs:3:9:\ndaemon db lock";

    /// THE-4162: a panic loop writes one report and counts its repeats there.
    #[test]
    fn report_panic_dedupes_same_site_into_one_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dedup = Mutex::new(PanicDedup::default());
        let paths: Vec<_> = (0..20)
            .map(|_| report_panic_in(tmp.path(), LOOPING_PANIC, 10, &dedup).expect("path"))
            .collect();
        assert!(paths.iter().all(|p| p == &paths[0]), "{paths:?}");
        assert_eq!(report_names(tmp.path()).len(), 1);
        let body = std::fs::read_to_string(&paths[0]).unwrap();
        assert!(body.contains("repeat: occurrence 20 at "), "{body}");
    }

    #[test]
    fn report_panic_same_site_other_thread_is_a_repeat() {
        let tmp = tempfile::tempdir().unwrap();
        let dedup = Mutex::new(PanicDedup::default());
        let other = LOOPING_PANIC.replace("tokio-runtime-worker", "main");
        let first = report_panic_in(tmp.path(), LOOPING_PANIC, 10, &dedup).unwrap();
        assert_eq!(report_panic_in(tmp.path(), &other, 10, &dedup), Some(first));
        assert_eq!(report_names(tmp.path()).len(), 1);
    }

    #[test]
    fn report_panic_different_payload_at_same_location_stays_distinct() {
        let tmp = tempfile::tempdir().unwrap();
        let dedup = Mutex::new(PanicDedup::default());
        let first = report_panic_in(tmp.path(), LOOPING_PANIC, 10, &dedup).unwrap();
        let other = LOOPING_PANIC.replace("daemon db lock", "different failure");
        let second = report_panic_in(tmp.path(), &other, 10, &dedup).unwrap();
        assert_ne!(first, second);
    }

    /// THE-4162: the root cause outlives any number of later, distinct panics.
    #[test]
    fn first_report_survives_retention() {
        // (limit, files kept): a limit of 1 still keeps first + newest.
        for (retain, kept) in [(3, 3), (1, 2)] {
            let tmp = tempfile::tempdir().unwrap();
            let dedup = Mutex::new(PanicDedup::default());
            let first = report_panic_in(tmp.path(), LOOPING_PANIC, retain, &dedup).unwrap();
            for i in 0..10 {
                let line = format!("thread 'main' panicked at src/b{i}.rs:1:1:\nboom");
                let path = report_panic_in(tmp.path(), &line, retain, &dedup).unwrap();
                assert!(path.exists(), "a returned report must survive pruning");
            }
            assert!(first.exists(), "first report evicted at retention {retain}");
            assert_eq!(report_names(tmp.path()).len(), kept);
        }
    }

    #[test]
    fn report_panic_rewrites_after_report_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let dedup = Mutex::new(PanicDedup::default());
        let first = report_panic_in(tmp.path(), LOOPING_PANIC, 10, &dedup).unwrap();
        // Third occurrence: not a power of two, so nothing would be appended.
        report_panic_in(tmp.path(), LOOPING_PANIC, 10, &dedup).unwrap();
        std::fs::remove_file(&first).unwrap();
        let again = report_panic_in(tmp.path(), LOOPING_PANIC, 10, &dedup).unwrap();
        let body = std::fs::read_to_string(&again).unwrap();
        assert!(body.contains("thegn crash report"), "{body}");
        assert_eq!(
            dedup.lock().unwrap().first.as_deref(),
            again.file_name().and_then(|n| n.to_str()),
            "the rewritten report takes over the protected place"
        );
    }

    #[test]
    fn reports_to_prune_protecting_skips_protected() {
        let names: Vec<String> = (1..=5)
            .map(|i| format!("2026010{i}T000000000-run.txt"))
            .collect();
        assert_eq!(
            reports_to_prune_protecting(names.clone(), 2, Some(&names[0])),
            names[1..4].to_vec()
        );
    }

    #[test]
    fn panic_dedup_key_strips_thread() {
        assert_eq!(
            panic_dedup_key(LOOPING_PANIC),
            "src/a.rs:3:9:\ndaemon db lock"
        );
        assert_eq!(panic_dedup_key("thegn panicked"), "thegn panicked");
    }

    #[test]
    fn prune_and_ack_over_a_temp_dir() {
        // Exercise the on-disk prune/ack helpers over an explicit temp dir
        // (no global-env mutation — hermetic under both nextest and cargo test).
        let dir = std::env::temp_dir().join(format!("tg-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..3 {
            let name = format!("2026010{}T000000000-run{i}.txt", i + 1);
            std::fs::write(dir.join(&name), b"x").unwrap();
        }
        prune_reports(&dir, 2, None, None);
        assert_eq!(report_names(&dir).len(), 2, "pruned to newest 2");

        // Acknowledge the oldest remaining; the other stays unacknowledged.
        let names = report_names(&dir);
        let all_ack: Vec<String> = Vec::new();
        assert_eq!(unacknowledged(&names, &all_ack).len(), 2);
        acknowledge(&dir.join(&names[0]));
        let entries: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        let acks: Vec<String> = entries
            .iter()
            .filter(|n| n.ends_with(".ack"))
            .cloned()
            .collect();
        assert_eq!(unacknowledged(&names, &acks).len(), 1);

        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn report_names_skips_symlinks_and_non_regular_files() {
        let dir = std::env::temp_dir().join(format!(
            "tg-crash-types-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("regular.txt"), b"safe").unwrap();
        std::fs::create_dir(dir.join("nested.txt")).unwrap();
        let sentinel = dir.with_extension("sentinel");
        std::fs::write(&sentinel, b"must not enter a bundle").unwrap();
        let link = dir.join("evil.txt");
        let linked = std::process::Command::new("ln")
            .args(["-s"])
            .arg(&sentinel)
            .arg(&link)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !linked {
            let _ = std::fs::remove_file(&sentinel); // best-effort: test cleanup: scratch removal must never fail the test
            let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
            return;
        }

        assert_eq!(report_names(&dir), vec!["regular.txt"]);

        let _ = std::fs::remove_file(&sentinel); // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn crash_report_creation_does_not_follow_existing_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "tg-crash-create-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target");
        let link = dir.join("report.txt");
        std::fs::write(&target, b"must remain unchanged").unwrap();
        let linked = std::process::Command::new("ln")
            .args(["-s"])
            .arg(&target)
            .arg(&link)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !linked {
            let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
            return;
        }

        assert!(create_report_file(&link).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"must remain unchanged");

        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn report_names_rejects_a_symlinked_crash_directory() {
        let root = std::env::temp_dir().join(format!(
            "tg-crash-dir-link-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let target = root.join("target");
        let link = root.join("crash");
        let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("outside.txt"), b"must not be included").unwrap();
        let linked = std::process::Command::new("ln")
            .args(["-s"])
            .arg(&target)
            .arg(&link)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !linked {
            let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup: scratch removal must never fail the test
            return;
        }

        assert!(report_names(&link).is_empty());

        let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup: scratch removal must never fail the test
    }
}
