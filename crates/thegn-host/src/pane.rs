//! A single pane: an emulator grid + history fed by a byte stream, plus a way to
//! send it input. Two transports back a pane, behind [`PaneIo`]:
//!   - **PTY** — a child process on a pseudo-terminal (the default). A blocking
//!     reader thread funnels bytes into the shared channel (portable-pty masters
//!     are blocking file handles — one reader per pane, never a `select!` over N
//!     masters in the event loop).
//!   - **Stream** — a managed-sandbox provider's native exec session (PTY over a
//!     WebSocket; see `thegn_svc::provider`), so an interactive pane attaches
//!     over the provider API with no vendor CLI. A tokio task relays the session's
//!     frames into the same channel and forwards stdin/resize back.
//!
//! Both feed the identical `PaneEvent` channel + waker, so the event loop, the
//! emulator, and the render plan are transport-blind.

use anyhow::{Context, Result};
use portable_pty::{MasterPty, PtySize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc as tokio_mpsc;

use thegn_core::history::{AnsiStripper, HistoryBuffer, UNKNOWN_CAPTURE, feed_bytes_to_history_at};
use thegn_svc::provider::{ExecControl, ExecFrame, ExecSession};

use crate::emulator::{AlacrittyEmulator, PaneEmulator};
use crate::pane_recovery::{ReachCell, SessionReach};
use crate::pane_writer::StdinSendError;

/// How long after a daemon reattach fed output still counts as scrollback replay.
const REPLAY_STAMP_WINDOW: std::time::Duration = std::time::Duration::from_millis(1500);

const STREAM_STDIN_CHUNK: usize = 32 << 10;
const STREAM_STDIN_MAX_CHUNKS: usize = 64;
const COMMAND_HISTORY_CAPACITY: usize = 1_000;
const MAX_CAPTURED_COMMAND_BYTES: usize = 4096;
static NEXT_PANE_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

fn next_pane_instance_id() -> u64 {
    NEXT_PANE_INSTANCE_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Osc133Mark {
    PromptStart,
    PromptEnd,
    CommandStart,
    CommandFinished,
    SecondaryPrompt,
}

#[derive(Default)]
struct Osc133Parser {
    state: u8,
    payload: Vec<u8>,
    overflow: bool,
}

impl Osc133Parser {
    fn feed(&mut self, bytes: &[u8]) -> Vec<(usize, Osc133Mark)> {
        let mut marks = Vec::new();
        for (index, &byte) in bytes.iter().enumerate() {
            match self.state {
                0 => {
                    if byte == 0x1b {
                        self.state = 1;
                    }
                }
                1 => match byte {
                    b']' => {
                        self.state = 2;
                        self.payload.clear();
                        self.overflow = false;
                    }
                    _ => self.state = if byte == 0x1b { 1 } else { 0 },
                },
                2 => match byte {
                    0x18 | 0x1a => self.reset(),
                    0x07 => {
                        if !self.overflow
                            && let Some(mark) = parse_osc133(&self.payload)
                        {
                            marks.push((index + 1, mark));
                        }
                        self.state = 0;
                    }
                    0x1b => self.state = 3,
                    _ => self.push_payload(byte),
                },
                3 => match byte {
                    0x18 | 0x1a => self.reset(),
                    b'\\' => {
                        if !self.overflow
                            && let Some(mark) = parse_osc133(&self.payload)
                        {
                            marks.push((index + 1, mark));
                        }
                        self.state = 0;
                    }
                    // Any other byte after ESC ends the OSC, as in the
                    // emulator's parser, and begins a new escape: an OSC
                    // left unterminated must not swallow the next mark.
                    b']' => {
                        self.state = 2;
                        self.payload.clear();
                        self.overflow = false;
                    }
                    0x1b => {
                        self.payload.clear();
                        self.overflow = false;
                        self.state = 1;
                    }
                    _ => self.reset(),
                },
                _ => self.reset(),
            }
        }
        marks
    }

    fn reset(&mut self) {
        self.state = 0;
        self.payload.clear();
        self.overflow = false;
    }

    fn push_payload(&mut self, byte: u8) {
        if self.payload.len() < 128 {
            self.payload.push(byte);
        } else {
            self.overflow = true;
        }
    }
}

fn parse_osc133(payload: &[u8]) -> Option<Osc133Mark> {
    if payload.iter().any(|byte| *byte < 0x20 || *byte == 0x7f) {
        return None;
    }
    let fields: Vec<_> = payload.split(|byte| *byte == b';').collect();
    if *fields.first()? != b"133" || fields.len() < 2 {
        return None;
    }
    let marker = fields[1];
    let mut has_kind = false;
    let mut has_aid = false;
    let mut has_status = false;
    let valid = match marker {
        b"A" | b"N" => fields[2..].iter().all(|field| {
            if field.starts_with(b"k=") {
                let kind = &field[2..];
                if has_kind || !(kind == b"i" || kind == b"s" || kind == b"c" || kind == b"r") {
                    return false;
                }
                has_kind = true;
                true
            } else if valid_aid(field) && !has_aid {
                has_aid = true;
                true
            } else {
                false
            }
        }),
        b"B" | b"C" => fields[2..].iter().all(|field| {
            if valid_aid(field) && !has_aid {
                has_aid = true;
                true
            } else {
                false
            }
        }),
        b"D" => fields[2..].iter().all(|field| {
            if valid_aid(field) && !has_aid {
                has_aid = true;
                true
            } else if !has_status
                && !field.is_empty()
                && field.iter().all(u8::is_ascii_digit)
                && std::str::from_utf8(field)
                    .ok()
                    .and_then(|status| status.parse::<u16>().ok())
                    .is_some_and(|status| status <= 255)
            {
                has_status = true;
                true
            } else {
                false
            }
        }),
        _ => false,
    };
    if !valid {
        return None;
    }
    match marker {
        b"A" | b"N"
            if fields[2..]
                .iter()
                .any(|field| *field == b"k=s" || *field == b"k=c" || *field == b"k=r") =>
        {
            Some(Osc133Mark::SecondaryPrompt)
        }
        b"A" | b"N" => Some(Osc133Mark::PromptStart),
        b"B" => Some(Osc133Mark::PromptEnd),
        b"C" => Some(Osc133Mark::CommandStart),
        b"D" => Some(Osc133Mark::CommandFinished),
        _ => None,
    }
}

fn valid_aid(field: &[u8]) -> bool {
    field.strip_prefix(b"aid=").is_some_and(|value| {
        !value.is_empty()
            && value
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(byte))
    })
}

/// Erase the last character of captured input for a backspace, never crossing
/// a line break. A multi-byte UTF-8 character is erased whole: popping a single
/// byte would leave a dangling lead byte that decodes as U+FFFD.
fn erase_last_char(bytes: &mut Vec<u8>) {
    let Some(&last) = bytes.last() else {
        return;
    };
    if last == b'\n' {
        return;
    }
    let len = bytes.len();
    // Erase a whole character only when the suffix is exactly one valid UTF-8
    // scalar; otherwise (orphan or malformed bytes) erase byte-wise.
    let cut = (len.saturating_sub(4)..len)
        .rev()
        .find(|&i| bytes[i] & 0xc0 != 0x80)
        .filter(|&i| std::str::from_utf8(&bytes[i..]).is_ok_and(|text| text.chars().count() == 1))
        .unwrap_or(len - 1);
    bytes.truncate(cut);
}

fn decode_edited_command(bytes: &[u8]) -> String {
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\x08' | b'\x7f' => {
                erase_last_char(&mut output);
                // Common terminal echo for erase is BS, space, BS.
                if bytes.get(index + 1) == Some(&b' ') && bytes.get(index + 2) == Some(&b'\x08') {
                    index += 2;
                }
            }
            b'\r' if bytes.get(index + 1) == Some(&b'\n') => {
                output.push(b'\n');
                index += 1;
            }
            b'\r' => {
                let line_start = output
                    .iter()
                    .rposition(|byte| *byte == b'\n')
                    .map_or(0, |i| i + 1);
                output.truncate(line_start);
            }
            byte => output.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&output).trim().to_string()
}

/// One completed command captured between OSC 133 prompt-end and command-start
/// marks. `history_position` is the absolute line count at B.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRecord {
    #[allow(dead_code)]
    pub command: String,
    /// Monotonic identity assigned to this captured run, independent of its row.
    pub run_id: u64,
    pub history_position: u64,
    /// True when capture stopped at the configured byte limit.
    pub truncated: bool,
}

#[derive(Default)]
struct CommandCapture {
    run_id: u64,
    history_position: u64,
    bytes: Vec<u8>,
    truncated: bool,
    ignore_prompt: bool,
}

#[cfg(test)]
#[path = "platform/pty_drop_witness.rs"]
mod pty_drop_witness;

/// How a pane talks to its process: a local PTY, or a provider exec session.
enum PaneIo {
    /// A local child on a pseudo-terminal. `stdin` is the bounded queue to the
    /// pane's dedicated writer thread (see `crate::pane_writer`): the raw
    /// PTY writer blocks once the child stops draining stdin, so it never
    /// lives on the event loop. `master` stays available for resize — an ioctl
    /// on a different channel, needing no ordering with stdin — until pane
    /// Drop moves it into the reaper parcel.
    Pty {
        master: Option<Box<dyn MasterPty + Send>>,
        stdin: crate::pane_writer::StdinTx,
    },
    /// A native provider exec session: stdin/resize go to the relay task over
    /// `control`; the task owns the underlying socket. `provider`/`sandbox_id`
    /// are retained so the pane's live session can be persisted for reattach.
    Stream {
        control: tokio_mpsc::Sender<ExecControl>,
        provider: String,
        sandbox_id: String,
    },
}

/// How a `Stream` pane opens its provider session.
pub enum ExecOpen {
    /// Start a fresh exec (the login shell etc.).
    Open(thegn_svc::provider::ExecSpec),
    /// Reattach to a persisted session id (the server replays scrollback).
    Attach {
        session: String,
        cols: u16,
        rows: u16,
        /// Fresh launch configuration used only after authoritative absence.
        /// Deferred resolvers run in the relay task, off the event loop.
        fallback: ExecFallback,
    },
}

/// The replacement launch configuration for an attach.
///
/// `Prepared` keeps existing callers working while launch preparation moves
/// behind the exact-session check. `Deferred` is consumed at most once and
/// only after absence is proven.
pub enum ExecFallback {
    Prepared(thegn_svc::provider::ExecSpec),
    // Existing production attach callers still pass prepared specs while they
    // migrate to deferred resolution.
    #[allow(dead_code)]
    Deferred(
        Box<
            dyn FnOnce()
                    -> futures::future::BoxFuture<'static, Result<thegn_svc::provider::ExecSpec>>
                + Send,
        >,
    ),
}

/// What a pane's reader thread emits (tagged with the pane id so one shared
/// channel multiplexes every pane's output to the event loop).
#[derive(Debug)]
pub enum PaneEvent {
    /// PTY output bytes for pane `id`.
    Output(u32, Vec<u8>),
    /// Pane `id`'s child exited (or the PTY closed); its reader thread is done.
    /// Carries the child's exit code when it could be reaped (`None` if the
    /// status was unavailable — e.g. a PTY read error), so the event loop can
    /// distinguish a clean exit from a crash (item 524). A stream pane whose
    /// session could not be reached, on the first attach or after a drop, also
    /// reports `None`; `PtyPane::session_reach` then says whether its process
    /// may still be alive, in which case the loop keeps the saved record.
    Exit(u32, Option<i32>),
    /// Pane `id`'s warm reattach found its persisted session gone (lease
    /// expired / daemon restarted — e.g. after a reboot) and degraded to a
    /// fresh session. The loop applies the pane's [`FallbackRestore`]:
    /// repaint the persisted scrollback tail + arm the relaunch overlay.
    SessionFallback(u32),
    /// Pane `id` reattached its existing session after a transient socket drop.
    /// The server replays scrollback immediately afterwards, which arrives
    /// through `feed` like live output — so the loop marks the pane's output
    /// solicited, exactly as it does for a resize repaint. The spawn grace can't
    /// cover this: the pane is old, only its connection is new.
    Reattached(u32),
    /// A fresh daemon open could not reach or start the daemon before creating
    /// a session. The loop can safely respawn this pane in-process.
    DaemonOpenFailed(u32, String),
    /// Pane `id` lost its session because the local pane daemon died. Sent as
    /// soon as the loss is confirmed, before the pane's `SessionFallback`,
    /// `DaemonOpenFailed` or `Exit`; all panes of one outage carry the same
    /// notice.
    DaemonOutage(u32, Arc<crate::pane_recovery::DaemonOutage>),
}

/// Inputs needed to replace a fresh daemon pane with an in-process PTY.
pub(crate) struct InProcessSpawn {
    pub argv: Vec<String>,
    pub cwd: Option<std::path::PathBuf>,
    pub env: Vec<(String, String)>,
    pub secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
    pub worktree: String,
}

/// What a stream pane restores when its warm reattach falls back to a fresh
/// session (see [`PaneEvent::SessionFallback`]): the persisted scrollback tail
/// to repaint and the recorded foreground command to offer relaunching.
/// Stashed on the pane at materialize time, taken by the loop on the event.
pub struct FallbackRestore {
    pub scrollback: String,
    pub relaunch: Option<String>,
}

pub struct PtyPane {
    /// Process-local identity that changes when a numeric pane id is reused.
    instance_id: u64,
    io: PaneIo,
    emulator: Box<dyn PaneEmulator>,
    rows: u16,
    cols: u16,
    /// The launched program's short name (e.g. `lazygit`, `yazi`, `nvim`, or the
    /// shell). Used to key per-program keybind overlays + remaps. Best-effort
    /// from the spawn argv — not a live foreground-process probe.
    program: String,
    /// Plain-text history ring (ANSI-stripped), parallel to the vt100 grid.
    /// Read by the search engine; populated by `feed` on each PTY output chunk.
    pub history: HistoryBuffer,
    /// Bytes of the in-progress line not yet terminated by '\n'. Flushed into
    /// `history` on newline or when it exceeds 4096 bytes.
    history_partial: Vec<u8>,
    pub(crate) clipboard: crate::queries::clipboard::Clipboard,
    pub(crate) query_parser: crate::queries::QueryParser,
    /// Stateful ANSI stripper carried across PTY read chunks so sequences that
    /// arrive split at a chunk boundary are handled correctly.
    history_stripper: AnsiStripper,
    command_mark_parser: Osc133Parser,
    command_capture_stripper: AnsiStripper,
    command_capture: Option<CommandCapture>,
    command_history: VecDeque<CommandRecord>,
    next_command_run_id: u64,
    command_integration_seen: bool,
    command_prompt_ready: bool,
    /// The child process id, captured before the child handle moves into the
    /// reader thread. Used to read the live working directory (see
    /// `crate::platform::proc::cwd_of`) at persist time so a resurrected pane
    /// can respawn where it was.
    pid: Option<u32>,
    /// The PTY child's shared process/group owner. `None` for Stream panes.
    child_process: Option<crate::pane_pty::PtyProcessOwner>,
    /// A foreground command to offer relaunching (e.g. `"nvim src/main.rs"`),
    /// shown as an overlay over the pane. Set when a resurrected pane had a
    /// captured command, or when a crashed pane is kept as a husk; cleared once
    /// the user accepts (Enter) or dismisses it. `None` for an ordinary pane.
    pending_relaunch: Option<String>,
    /// For a `Stream` pane: the provider session id, published by the relay task
    /// once the server announces it, read at persist time for reattach. `None`
    /// for a PTY pane (and until the announcement lands).
    session_cell: Option<Arc<Mutex<Option<String>>>>,
    /// For a `Stream` pane: whether dropping the pane DETACHES its session
    /// (keeps the server-side process running) instead of killing it. Default
    /// false — an explicit close must not leak a live process into a relay
    /// lease; quit marks its center-tree panes detached before returning.
    detach_on_drop: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Dropping this sender wakes a blocked stream relay without polling.
    _relay_lifetime: Option<tokio::sync::oneshot::Sender<()>>,
    /// For a `Stream` pane: the session's PTY child pid on the local host
    /// (the pane daemon's child; 0 = unknown), published by the relay task.
    /// Lets the cwd/foreground-command capture work for daemon
    /// panes. `None` for a PTY pane (which carries `pid` directly).
    pid_cell: Option<Arc<std::sync::atomic::AtomicU32>>,
    /// What the relay knows about this pane's session. Always `Live` for a PTY.
    reach: Arc<ReachCell>,
    /// Restore payload applied when this pane's warm reattach degrades to a
    /// fresh session (see [`PaneEvent::SessionFallback`]).
    fallback_restore: Option<FallbackRestore>,
    /// The pane's session died with the local daemon and the pane has no new
    /// one yet. The outage status speaks for it, so its fallback or exit must
    /// not replace that status with a generic one.
    lost_to_outage: bool,
    in_process_fallback: Option<InProcessSpawn>,
    /// Predictive local-echo state — instant keystroke echo on a high-latency
    /// remote pane (the srtt gate auto-enables only on a slow link). See `predict`.
    predictor: crate::predict::Predictor,
    /// Monotonic base for the predictor's round-trip timing (ms since creation).
    predict_clock: std::time::Instant,
    /// Time-travel recording ring (`[replay]`). `None` when replay is disabled —
    /// then `feed` does a single null check and allocates nothing.
    record: Option<crate::replay::Recording>,
    /// Corner panes receive parser-filtered fragments, so their byte stream is
    /// not safe to retain as an independently replayable recording.
    corner_role: bool,
    /// Who parses this pane's output into the grid. `false` (default for PTY
    /// panes): the READER THREAD feeds via the emulator's
    /// [`crate::emulator::FeedSink`] — the
    /// expensive escape parsing runs off the event loop, which then only scans
    /// the bytes (queries/OSC/history/predictor). `true`: the loop's
    /// [`PtyPane::feed`] advances the emulator — required for the corner
    /// overlay pane (the kitty relay must feed text pieces at exact positions)
    /// and for Stream panes (no reader thread). Exactly one side ever parses a
    /// given stream — two parsers would split escape state.
    loop_fed: Arc<std::sync::atomic::AtomicBool>,
    /// When the last output chunk was fed to this pane ([`Self::feed`]). Only
    /// touched on the run-loop thread. Feeds the activity FSM's output-hint
    /// signal (see `agent_output`); scrollback repaint on restore bypasses
    /// `feed` and never stamps.
    last_output_at: Option<std::time::Instant>,
    /// When output from this pane was last *solicited* by the user — a keystroke
    /// ([`Self::write_input`]) or a real geometry change ([`Self::resize`], whose
    /// SIGWINCH makes full-screen TUIs clear and redraw). Output shortly after
    /// either is echo or repaint, not agent work. Host-generated protocol replies
    /// go through [`Self::write_reply`] and deliberately don't stamp, so an app's
    /// answer to a DA/DSR query isn't masked as echo.
    last_input_at: Option<std::time::Instant>,
    /// Last input that came from the user. Unlike `last_input_at`, this excludes
    /// host relaunch writes and resize/replay repaint stamps.
    last_user_input_at: Option<std::time::Instant>,
    /// End of the window in which fed output is a scrollback replay (set by a
    /// daemon reattach). Lines completed inside it are stamped with
    /// [`UNKNOWN_CAPTURE`] rather than the replay moment (THE-2241).
    replay_until: Option<std::time::Instant>,
    /// A stream resize queued while its bounded control channel was full.
    pending_resize: Option<(u16, u16)>,
}

/// Reap a PTY pane's child off the dropping thread when the pane goes away.
///
/// Teardown used to be *implicit*: dropping the pane closes the PTY master,
/// which SIGHUPs the child's foreground process group. That works for a shell,
/// so it looked like a general rule — and `panes.rs`'s `detach_pane` documents
/// it as one ("plain in-process PTY panes … still die on drop"). It isn't. A
/// TUI that traps or ignores SIGHUP survives the master close with its slave
/// fds open, and the reader thread is parked in `wait()`, so nothing ever
/// reaps it. `yazi` is exactly such a program, which is how the file drawer
/// leaked one live yazi per pool eviction — hundreds of processes and
/// gigabytes of RSS over a long session.
///
/// So terminate explicitly. `killpg` on the child's group (portable-pty makes
/// the child a session leader, so pgid == pid) also reaps whatever it spawned
/// — yazi's `ueberzugpp` preview helper being the one that actually grows.
///
/// One thing it deliberately does NOT do: touch `Stream` panes. They have no
/// local child; whether their server-side
///   session is killed or detached is the relay task's business, governed by
///   `detach_on_drop`.
/// The recording ring and PTY master move into the reaper parcel too. The
/// owner sends TERM/KILL and waits before releasing it, so teardown does not
/// depend on master-close SIGHUP; the reader has its own cloned handle and sees
/// EOF when the slave side closes.
impl Drop for PtyPane {
    fn drop(&mut self) {
        if !matches!(self.io, PaneIo::Pty { .. }) {
            return;
        }
        if let Some(process) = &self.child_process {
            // The reader receipt is deliberately not joined on the UI thread:
            // it can be blocked in bounded_channel::blocking_send waiting for
            // this loop to drain events. Joining here could deadlock the loop;
            // process teardown is serialized through the shared owner instead.
            let emulator = std::mem::replace(
                &mut self.emulator,
                Box::new(crate::pane_pty::InertPaneEmulator),
            );
            let history = std::mem::replace(&mut self.history, HistoryBuffer::new(1));
            let history_partial = std::mem::take(&mut self.history_partial);
            let record = self.record.take();
            let master = match &mut self.io {
                PaneIo::Pty { master, .. } => master.take(),
                PaneIo::Stream { .. } => None,
            };
            process.terminate_and_reap_detached_with(Box::new((
                emulator,
                history,
                history_partial,
                record,
                master,
            )));
        }
    }
}

/// Derive a pane's program name from its spawn argv. Handles the common
/// `sh -c "exec <prog> …"` / `sh -lc "<prog> …"` tool-launch shape by reaching
/// past the shell to the first word of the command string; otherwise uses the
/// file stem of `argv[0]`. Returns `""` for an empty argv.
pub fn program_name(argv: &[String]) -> String {
    let stem = |s: &str| -> String {
        std::path::Path::new(s)
            .file_stem()
            .map(|o| o.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let Some(first) = argv.first() else {
        return String::new();
    };
    let base = stem(first);
    // A shell running an inline command: `sh -c "exec yazi"` → "yazi".
    if is_interactive_shell(&base)
        && let Some(cmd) = argv
            .iter()
            .skip(1)
            // Shell options end at `--` or at the first positional operand
            // (for example, a script path). Never interpret later arguments
            // as shell flags.
            .take_while(|a| {
                let arg = a.as_str();
                arg != "--" && arg != "-" && arg.starts_with('-')
            })
            .position(|a| {
                a.strip_prefix('-')
                    .is_some_and(|flags| !flags.starts_with('-') && flags.contains('c'))
            })
            .and_then(|i| argv.get(i + 2))
    {
        // Strip a leading `exec ` and take the first bare word.
        let cmd = cmd.trim().strip_prefix("exec ").unwrap_or(cmd.trim());
        if let Some(word) = cmd.split_whitespace().next() {
            // Only descend when the word is a literal program path — a word
            // carrying shell metacharacters (e.g. the `${SHELL:-/bin/sh}`
            // login-shell placeholder) is not a path; stemming it yields
            // garbage like `sh}`, so fall back to the outer shell name.
            //
            // Likewise an inline SCRIPT rather than a command: a first word
            // that is an assignment (`i=0;`), carries a separator or
            // redirection, or is a shell keyword/builtin (`while`, `cd`, …)
            // names no program. Those sessions are the shell's.
            const NOT_A_PROGRAM: &[&str] = &[
                "while", "until", "for", "if", "case", "do", "then", "else", "function", "time",
                "!", "[", "[[", ":", ".", "cd", "export", "set", "unset", "trap", "source", "eval",
                "local", "readonly", "declare", "typeset", "umask", "ulimit", "wait", "true",
                "false", "test", "printf", "echo", "read",
            ];
            let scripty = word.contains([
                '$', '{', '}', '(', ')', '`', ';', '=', '|', '&', '<', '>', '"', '\'', '\\',
            ]) || NOT_A_PROGRAM.contains(&word);
            if !scripty {
                return stem(word);
            }
        }
    }
    base
}

/// Short program name for an agent exec pane: the file stem of the command's
/// first word when it is a literal path (`~/.thegn/pi/bin/pi --acp` → `pi`),
/// else the agent's config name (a word carrying shell metacharacters isn't a
/// path — stemming it yields garbage).
pub fn agent_program_name(cmd: &str, choice: &str) -> String {
    cmd.split_whitespace()
        .next()
        .filter(|w| !w.contains(['$', '{', '}', '(', ')', '`']))
        .and_then(|w| std::path::Path::new(w).file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| choice.to_string())
}

/// Whether `program` (a short program name from [`program_name`]) is an
/// interactive shell. Used by attention routing (item 524) to keep routine
/// shell closes from generating notifications.
pub fn is_interactive_shell(program: &str) -> bool {
    matches!(
        program.strip_prefix('-').unwrap_or(program),
        "sh" | "bash" | "zsh" | "dash" | "fish"
    )
}

/// Whether a *clean* exit of a pane running `program` is routine noise rather
/// than a task worth surfacing. Interactive shells qualify (closing a prompt is
/// not news) and so does an **empty** program name: an empty name means we never
/// resolved what the pane was running (an internal/transient/placeholder pane,
/// or a spawn whose argv we couldn't name), so a "process finished" notification
/// would be meaningless. A non-zero exit is still surfaced as a crash by the
/// caller regardless of this — only clean exits are suppressed here.
pub fn is_routine_pane(program: &str) -> bool {
    program.is_empty() || is_interactive_shell(program)
}

/// The short program name of an argv's first word (`/usr/bin/claude --foo` →
/// `claude`). `None` when there is no argv or the stem comes out empty, which
/// means we couldn't tell what the process is — callers treat that as "unknown"
/// rather than guessing.
fn program_stem(argv: &[String]) -> Option<String> {
    let name = std::path::Path::new(argv.first()?)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    (!name.is_empty()).then_some(name)
}

/// Whether `program` is a sandbox/remote transport rather than the user's actual
/// foreground program — its child process is the runtime shim, so relaunching
/// it from the host is meaningless. Used to skip foreground-command capture for
/// containerized/remote panes, and by the exit classifier
/// (`pty_drain::is_daemon_agent_exit`): a sandboxed/remote pane's spawn argv
/// NAMES the wrapper, so without this exclusion every shell exit on such a
/// worktree would read as an agent exit.
pub(crate) fn is_runtime_wrapper(program: &str) -> bool {
    matches!(
        program,
        "podman" | "docker" | "conmon" | "runc" | "crun" | "bwrap" | "systemd-run" | "ssh"
    )
}

// The process-introspection primitives (`foreground_child`, `cwd_of`, `cmdline`)
// used to be `/proc` reads inlined here, which silently returned `None` on every
// non-Linux platform. They now live behind `platform::proc`, which implements
// them per-OS (`/proc` on Linux, libproc/sysctl on macOS).
use crate::platform::proc;

impl PtyPane {
    /// Spawn `argv` (already composed by `sandbox::enter_argv`) in `cwd` on a
    /// fresh PTY of `rows`x`cols`, injecting `env` (key/value pairs) into the
    /// child — agent panes expect `THEGN_WORKTREE`/`_BRANCH`; a plain pane
    /// passes an empty slice. Reader-thread events arrive on `tx`, tagged with
    /// `id` so a shared channel can carry every pane's output.
    ///
    /// `waker` (when present) is pulsed after every send so the main loop's
    /// blocking `poll_input(None)` returns immediately to drain PTY output — this
    /// is what makes the loop event-driven (zero idle wakeups) rather than polled.
    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub fn spawn_with_env(
        id: u32,
        argv: &[String],
        cwd: Option<&std::path::Path>,
        env: &[(String, String)],
        rows: u16,
        cols: u16,
        tx: tokio_mpsc::Sender<PaneEvent>,
        waker: Option<TerminalWaker>,
    ) -> Result<Self> {
        Self::spawn_with_env_and_secret(id, argv, cwd, env, rows, cols, tx, waker, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with_env_and_secret(
        id: u32,
        argv: &[String],
        cwd: Option<&std::path::Path>,
        env: &[(String, String)],
        rows: u16,
        cols: u16,
        tx: tokio_mpsc::Sender<PaneEvent>,
        waker: Option<TerminalWaker>,
        secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
    ) -> Result<Self> {
        // Off-thread grid feed: the reader thread owns a FeedSink (the shared
        // FairMutex<Term> + its own Processor — alacritty's shipped
        // reader/render split), so the expensive escape parsing runs on the
        // reader, off the event loop. The loop still receives the raw bytes
        // for its cheap scans (queries/OSC/history/predictor) and damage
        // marking. `loop_fed` opts a pane back to on-loop parsing (corner
        // overlay; Stream panes).
        let emulator: Box<dyn PaneEmulator> = Box::new(AlacrittyEmulator::new(rows, cols, 10_000));
        let feeder = emulator.feeder();
        let loop_fed = Arc::new(std::sync::atomic::AtomicBool::new(feeder.is_none()));

        // The PTY open + reader thread live in `pane_pty` so the pane daemon's
        // session actor spawns the identical PTY (with `waker: None` and no
        // feed sink — a daemon keeps no grid).
        let pty = crate::pane_pty::open_pty(
            id,
            argv,
            cwd,
            env,
            rows,
            cols,
            tx,
            waker,
            feeder.map(|f| (f, Arc::clone(&loop_fed))),
            secret_env_file,
        )?;

        Ok(Self {
            instance_id: next_pane_instance_id(),
            io: PaneIo::Pty {
                master: Some(pty.master),
                stdin: crate::pane_writer::spawn_stdin_writer(
                    pty.writer,
                    crate::pane_writer::WriterLog::Pane { pane: id },
                ),
            },
            emulator,
            rows,
            cols,
            program: program_name(argv),
            history: HistoryBuffer::new(10_000),
            history_partial: Vec::new(),
            clipboard: crate::queries::clipboard::Clipboard::default(),
            query_parser: crate::queries::QueryParser::default(),
            history_stripper: AnsiStripper::default(),
            command_mark_parser: Osc133Parser::default(),
            command_capture_stripper: AnsiStripper::default(),
            command_capture: None,
            command_history: VecDeque::new(),
            next_command_run_id: 1,
            command_integration_seen: false,
            command_prompt_ready: false,
            pid: pty.pid,
            child_process: Some(pty.process),
            pending_relaunch: None,
            session_cell: None,
            detach_on_drop: None,
            _relay_lifetime: None,
            pid_cell: None,
            reach: Arc::new(ReachCell::new(SessionReach::Live)),
            fallback_restore: None,
            lost_to_outage: false,
            in_process_fallback: None,
            predictor: crate::predict::Predictor::new(),
            predict_clock: std::time::Instant::now(),
            record: None,
            corner_role: false,
            loop_fed,
            last_output_at: None,
            last_input_at: None,
            last_user_input_at: None,
            replay_until: None,
            pending_resize: None,
        })
    }

    /// Spawn a `Stream` pane backed by an exec-session source — a managed
    /// sandbox's native exec API, or the pane daemon (see
    /// `crate::pane_source::ExecSource`). Non-blocking: a relay task runs on
    /// `rt` that opens the session (`open` ⇒ `source.open`, or a reattach), pumps
    /// its output into `tx` as [`PaneEvent`]s (pulsing `waker`), forwards
    /// stdin/resize from the pane's control channel, and publishes the provider
    /// session id for persistence. A connect/exec failure surfaces as an `Exit`.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_stream(
        id: u32,
        source: Arc<dyn crate::pane_source::ExecSource>,
        provider_name: String,
        sandbox_id: String,
        open: ExecOpen,
        program: String,
        rows: u16,
        cols: u16,
        tx: tokio_mpsc::Sender<PaneEvent>,
        waker: Option<TerminalWaker>,
        rt: &tokio::runtime::Handle,
        request_id: Option<crate::perf_timing::PaneRequestId>,
    ) -> Self {
        Self::spawn_stream_with_secret(
            id,
            source,
            provider_name,
            sandbox_id,
            open,
            program,
            rows,
            cols,
            tx,
            waker,
            rt,
            request_id,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_stream_with_secret(
        id: u32,
        source: Arc<dyn crate::pane_source::ExecSource>,
        provider_name: String,
        sandbox_id: String,
        open: ExecOpen,
        program: String,
        rows: u16,
        cols: u16,
        tx: tokio_mpsc::Sender<PaneEvent>,
        waker: Option<TerminalWaker>,
        rt: &tokio::runtime::Handle,
        request_id: Option<crate::perf_timing::PaneRequestId>,
        secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
    ) -> Self {
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel::<ExecControl>(256);
        let session_cell: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        // An ATTACH pane already knows its session id — seed the cell NOW, not
        // when the relay's connect completes: `provider_session()` drives the
        // compositor's already-shown dedup (THE-85's drain re-plans against it
        // batch by batch, and two batches for one worktree can drain back to
        // back), so a pre-announce window would let the same live session be
        // attached twice. The relay re-seeds the cell identically from the
        // watch's initial value (relay_session), and a fallback to a FRESH
        // session overwrites it — early seeding only closes the window.
        if let ExecOpen::Attach { session, .. } = &open
            && let Ok(mut c) = session_cell.lock()
        {
            *c = Some(session.clone());
        }
        let detach_on_drop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pid_cell = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let reach = Arc::new(ReachCell::new(match &open {
            ExecOpen::Attach { .. } => SessionReach::Attaching,
            ExecOpen::Open(_) => SessionReach::Live,
        }));
        let (lifetime, owner_gone) = tokio::sync::oneshot::channel();
        let spawn_phase = crate::perf_timing::LaunchPhase::start("pane.stream_relay_schedule");
        rt.spawn(relay_exec_owned_with_secret(
            id,
            source,
            provider_name.clone(),
            sandbox_id.clone(),
            open,
            tx,
            waker,
            ctrl_rx,
            session_cell.clone(),
            detach_on_drop.clone(),
            pid_cell.clone(),
            reach.clone(),
            request_id,
            Some(owner_gone),
            secret_env_file,
        ));
        spawn_phase.finish();
        Self {
            instance_id: next_pane_instance_id(),
            io: PaneIo::Stream {
                control: ctrl_tx,
                provider: provider_name,
                sandbox_id,
            },
            emulator: Box::new(AlacrittyEmulator::new(rows, cols, 10_000)),
            rows,
            cols,
            program,
            history: HistoryBuffer::new(10_000),
            history_partial: Vec::new(),
            clipboard: crate::queries::clipboard::Clipboard::default(),
            query_parser: crate::queries::QueryParser::default(),
            history_stripper: AnsiStripper::default(),
            command_mark_parser: Osc133Parser::default(),
            command_capture_stripper: AnsiStripper::default(),
            command_capture: None,
            command_history: VecDeque::new(),
            next_command_run_id: 1,
            command_integration_seen: false,
            command_prompt_ready: false,
            pid: None,
            child_process: None,
            pending_relaunch: None,
            session_cell: Some(session_cell),
            detach_on_drop: Some(detach_on_drop),
            _relay_lifetime: Some(lifetime),
            pid_cell: Some(pid_cell),
            reach,
            fallback_restore: None,
            lost_to_outage: false,
            in_process_fallback: None,
            predictor: crate::predict::Predictor::new(),
            predict_clock: std::time::Instant::now(),
            record: None,
            corner_role: false,
            // Stream frames arrive via the relay task's Output events with no
            // reader-side feeder — the loop parses them.
            loop_fed: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            last_output_at: None,
            last_input_at: None,
            last_user_input_at: None,
            replay_until: None,
            pending_resize: None,
        }
    }

    /// The pane's child pid on the local host: the PTY child directly, or —
    /// for a daemon-backed stream pane — the daemon session's child as
    /// published by the relay (0 in the cell = not announced yet). `None` for
    /// provider streams and for a daemon reached over the network, whose pid
    /// isn't host-meaningful (their source's `session_pid` withholds it).
    pub(crate) fn live_pid(&self) -> Option<u32> {
        if self.pid.is_some() {
            return self.pid;
        }
        match self
            .pid_cell
            .as_ref()?
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            0 => None,
            p => Some(p),
        }
    }

    /// The pane's current working directory, read live from the OS (see
    /// `crate::platform::proc`). `None` when the pid is unknown, the process is
    /// gone, or the cwd isn't resolvable — e.g. a sandbox runtime whose cwd isn't
    /// host-meaningful (the caller gates capture on the host backend regardless),
    /// or a platform with no implementation.
    pub fn cwd(&self) -> Option<std::path::PathBuf> {
        let pid = self.live_pid()?;
        proc::cwd_of(pid)
    }

    /// The pane's live foreground command (argv + cwd): the shell's foreground
    /// child job, when it is a real non-shell program. `None` for an idle shell
    /// prompt, a nested shell, a sandbox/remote runtime child, an unknown pid, or
    /// a platform `crate::platform::proc` has no implementation for. Captured
    /// at persist time so a resurrected or crashed pane can offer to relaunch
    /// what was running.
    ///
    /// Deliberately a single hop that gives up on a nested shell or a runtime
    /// wrapper, unlike [`Self::foreground_program`]: a nested shell is not worth
    /// relaunching, and the inner process of a container/remote pane can't be
    /// relaunched from the host at all, so offering either would be a lie.
    pub fn foreground_command(&self) -> Option<crate::session::PaneCmd> {
        let shell = self.live_pid()?;
        let child = proc::foreground_child(shell)?;
        let argv = proc::cmdline(child)?;
        let name = program_stem(&argv)?;
        if is_interactive_shell(&name) || is_runtime_wrapper(&name) {
            return None;
        }
        let cwd = proc::cwd_of(child).map(|p| p.to_string_lossy().into_owned());
        Some(crate::session::PaneCmd { argv, cwd })
    }

    /// The short program name of whatever is *actually* running in this pane
    /// right now — the live answer that [`Self::program`] (the spawn argv) can't
    /// give. `None` for an idle shell prompt, which is exactly the signal the
    /// activity FSM needs: a prompt sitting there is not work.
    ///
    /// Unlike [`Self::foreground_command`] this descends *through* sandbox and
    /// remote wrappers (`bwrap`/`podman`/`ssh`/…) to the innermost real program,
    /// so an agent running inside a container is identified as that agent rather
    /// than as its shim. That is what lets an agent the user started by hand —
    /// typing `claude` at a shell prompt, where the spawn argv says `zsh` — be
    /// recognized at all.
    pub fn foreground_program(&self) -> Option<String> {
        foreground_program_for_pid(self.live_pid()?)
    }

    /// The launched program's short name (keys per-program keybind overlays).
    pub fn program(&self) -> &str {
        &self.program
    }

    pub(crate) fn is_stream(&self) -> bool {
        matches!(&self.io, PaneIo::Stream { .. })
    }

    pub(crate) fn set_in_process_fallback(&mut self, spec: Option<InProcessSpawn>) {
        self.in_process_fallback = spec;
    }

    pub(crate) fn take_in_process_fallback(&mut self) -> Option<InProcessSpawn> {
        self.in_process_fallback.take()
    }

    /// Mark the output that is about to arrive as *solicited* — a repaint the
    /// user or the transport caused, not agent work. Used for a daemon reattach's
    /// scrollback replay ([`PaneEvent::Reattached`]); [`Self::resize`] does the
    /// same inline for its SIGWINCH repaint.
    pub fn mark_output_solicited(&mut self) {
        self.last_input_at = Some(std::time::Instant::now());
        // The replay carries no capture times of its own; stamping it `now`
        // would make days-old lines read as fresh.
        self.replay_until = Some(std::time::Instant::now() + REPLAY_STAMP_WINDOW);
    }

    /// Capture time for lines completed by a chunk fed right now: the freezable
    /// clock, or [`UNKNOWN_CAPTURE`] while a reattach replay is arriving.
    fn capture_stamp(&self) -> std::time::SystemTime {
        match self.replay_until {
            Some(end) if std::time::Instant::now() < end => UNKNOWN_CAPTURE,
            _ => crate::e2e_freeze::clock(),
        }
    }

    /// The command this pane is offering to relaunch, if any (drives the
    /// overlay; `Some` means the pane is awaiting an Enter/dismiss).
    pub fn pending_relaunch(&self) -> Option<&str> {
        self.pending_relaunch.as_deref()
    }

    /// Arm (or clear) the relaunch overlay for this pane.
    pub fn set_pending_relaunch(&mut self, cmd: Option<String>) {
        self.pending_relaunch = cmd;
    }

    /// Take the pending relaunch command, clearing the overlay (on Enter).
    pub fn take_pending_relaunch(&mut self) -> Option<String> {
        self.pending_relaunch.take()
    }

    /// Mark this pane detached-on-drop: dropping it DETACHES its server-side
    /// session (the process keeps running, reattachable by the next launch)
    /// instead of killing it. Quit marks its center-tree panes; the default
    /// (kill) is what every explicit close path needs. No-op for PTY panes.
    pub fn set_detach_on_drop(&self, on: bool) {
        if let Some(flag) = &self.detach_on_drop {
            flag.store(on, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// What a worktree delete must stop before the folder goes (THE-2736): the
    /// PTY child's owner, or a daemon session's local child. `None` for a
    /// remote/provider stream, whose process isn't on this host.
    pub(crate) fn delete_stop(&self) -> Option<crate::worktree_lifecycle::PaneStop> {
        if let Some(owner) = &self.child_process {
            return Some(crate::worktree_lifecycle::PaneStop::Owned(owner.clone()));
        }
        if self.is_daemon_backed() {
            return self
                .live_pid()
                .map(crate::worktree_lifecycle::PaneStop::Group);
        }
        None
    }

    /// Whether this pane is backed by the pane daemon (survives UI exit).
    pub fn is_daemon_backed(&self) -> bool {
        matches!(&self.io, PaneIo::Stream { provider, .. } if provider == "daemon")
    }

    /// Test-only clone of the detach-on-drop flag, so a reaping path's test can
    /// assert the pane was marked detached before it left the table. `None` for
    /// PTY panes (no daemon session to keep alive).
    #[cfg(test)]
    pub(crate) fn detach_flag_handle(&self) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        self.detach_on_drop.clone()
    }

    pub(crate) fn set_lost_to_outage(&mut self, lost: bool) {
        self.lost_to_outage = lost;
    }

    pub(crate) fn lost_to_outage(&self) -> bool {
        self.lost_to_outage
    }

    /// Stash the restore payload for a possible reattach fallback (set at
    /// materialize time from the tab's persisted scrollback/command hints).
    pub fn set_fallback_restore(&mut self, scrollback: Option<String>, relaunch: Option<String>) {
        self.fallback_restore =
            (scrollback.is_some() || relaunch.is_some()).then(|| FallbackRestore {
                scrollback: scrollback.unwrap_or_default(),
                relaunch,
            });
    }

    /// Take the fallback-restore payload (on [`PaneEvent::SessionFallback`]).
    pub fn take_fallback_restore(&mut self) -> Option<FallbackRestore> {
        self.fallback_restore.take()
    }

    /// Feed PTY output into the emulator grid (loop-fed panes only — a
    /// reader-fed pane's grid was already advanced on its reader thread) and
    /// the plain-text history ring. Drain-without-render is just this without
    /// a subsequent compose.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.feed_generation(bytes, true);
    }

    /// Feed bytes; `admit_capture == false` marks bytes retained across a
    /// session-generation barrier: they stay visible in the pane but neither
    /// count as output from the new session nor feed command capture.
    pub(crate) fn feed_generation(&mut self, bytes: &[u8], admit_capture: bool) {
        if admit_capture {
            self.last_output_at = Some(std::time::Instant::now());
        }
        if self.loop_fed.load(std::sync::atomic::Ordering::Relaxed) {
            self.emulator.advance(bytes);
        }
        // Server output is authoritative (and carries the echoed keystrokes), so
        // it retires the prediction overlay + folds a round-trip sample into srtt.
        // Reader-fed panes already advanced their emulator on the reader thread.
        let now = self.predict_now_ms();
        let cursor = self.emulator.cursor();
        let emulator = &self.emulator;
        let cell = |r: usize, c: usize| {
            let (r, c) = (u16::try_from(r).ok()?, u16::try_from(c).ok()?);
            emulator.cell(r, c).map(|g| g.text)
        };
        self.predictor
            .on_server_output(now, (cursor.0 as usize, cursor.1 as usize), &cell);
        let stamp = self.capture_stamp();
        if !admit_capture {
            self.feed_history_segment(bytes, stamp);
            self.prune_command_history();
            if let Some(rec) = &mut self.record {
                rec.push_bytes(bytes, std::time::Instant::now());
            }
            return;
        }
        let marks = self.command_mark_parser.feed(bytes);
        let mut start = 0;
        for (end, mark) in marks {
            self.feed_history_segment(&bytes[start..end], stamp);
            self.handle_command_mark(mark);
            start = end;
        }
        self.feed_history_segment(&bytes[start..], stamp);
        self.prune_command_history();
        // Time-travel recording tap: a third sink beside the emulator and the
        // history ring. `None` (replay disabled) ⇒ one null check, zero alloc.
        if let Some(rec) = &mut self.record {
            rec.push_bytes(bytes, std::time::Instant::now());
        }
    }

    fn feed_history_segment(&mut self, bytes: &[u8], stamp: std::time::SystemTime) {
        if let Some(capture) = &mut self.command_capture
            && !capture.ignore_prompt
            && !capture.truncated
        {
            // Decode a byte at a time so cursor-forward operations cannot
            // expand a single PTY slice into an unbounded temporary buffer.
            let mut decoded = Vec::with_capacity(256);
            let mut index = 0;
            while index < bytes.len() {
                let byte = bytes[index];
                if byte == b'\x08' || byte == b'\x7f' {
                    erase_last_char(&mut capture.bytes);
                    if bytes.get(index + 1) == Some(&b' ') && bytes.get(index + 2) == Some(&b'\x08')
                    {
                        index += 2;
                    }
                    index += 1;
                    continue;
                }
                let before = capture.bytes.len();
                decoded.clear();
                self.command_capture_stripper
                    .strip_into(std::slice::from_ref(&byte), &mut decoded);
                let remaining = MAX_CAPTURED_COMMAND_BYTES.saturating_sub(before);
                let copied = decoded.len().min(remaining);
                capture.bytes.extend_from_slice(&decoded[..copied]);
                if copied < decoded.len() {
                    capture.truncated = true;
                    break;
                }
                index += 1;
            }
        }
        feed_bytes_to_history_at(
            bytes,
            &mut self.history,
            &mut self.history_partial,
            &mut self.history_stripper,
            stamp,
        );
    }

    fn handle_command_mark(&mut self, mark: Osc133Mark) {
        match mark {
            Osc133Mark::PromptEnd => {
                self.command_integration_seen = true;
                let continuation = self
                    .command_capture
                    .as_ref()
                    .is_some_and(|capture| capture.ignore_prompt);
                // `B` after a secondary prompt (PS2) is not an untouched prompt.
                self.command_prompt_ready = !continuation;
                if continuation {
                    if let Some(capture) = self.command_capture.as_mut() {
                        capture.ignore_prompt = false;
                    }
                } else {
                    let run_id = self.next_command_run_id;
                    self.next_command_run_id = self.next_command_run_id.wrapping_add(1);
                    self.command_capture = Some(CommandCapture {
                        run_id,
                        history_position: self
                            .history_stripper
                            .current_line_position(&self.history),
                        ..CommandCapture::default()
                    });
                    self.command_capture_stripper = AnsiStripper::default();
                }
            }
            Osc133Mark::CommandStart => {
                self.command_prompt_ready = false;
                if let Some(capture) = self.command_capture.take() {
                    let command = decode_edited_command(&capture.bytes);
                    if !command.is_empty() {
                        if self.command_history.len() == COMMAND_HISTORY_CAPACITY {
                            self.command_history.pop_front();
                        }
                        self.command_history.push_back(CommandRecord {
                            command,
                            run_id: capture.run_id,
                            history_position: capture.history_position,
                            truncated: capture.truncated,
                        });
                    }
                }
            }
            Osc133Mark::SecondaryPrompt => {
                self.command_prompt_ready = false;
                if let Some(capture) = &mut self.command_capture {
                    capture.ignore_prompt = true;
                }
            }
            Osc133Mark::PromptStart | Osc133Mark::CommandFinished => {
                self.command_prompt_ready = false;
                self.command_capture = None;
            }
        }
    }

    pub(crate) fn reset_command_capture(&mut self, reset_availability: bool) {
        self.command_mark_parser.reset();
        self.command_capture = None;
        self.command_capture_stripper = AnsiStripper::default();
        if reset_availability {
            self.command_integration_seen = false;
            self.command_prompt_ready = false;
            self.command_history.clear();
        }
    }

    fn prune_command_history(&mut self) {
        let oldest_history_position = self.history.oldest_line_position();
        while self
            .command_history
            .front()
            .is_some_and(|record| record.history_position < oldest_history_position)
        {
            self.command_history.pop_front();
        }
    }

    /// Whether this pane has received a valid OSC 133 shell-integration mark.
    #[allow(dead_code)]
    pub fn command_capture_available(&self) -> bool {
        self.command_integration_seen
    }

    /// Whether OSC 133 currently says the shell is at an untouched prompt.
    pub(crate) fn command_prompt_ready(&self) -> bool {
        self.command_prompt_ready && self.command_integration_seen
    }

    /// Completed command records still covered by the pane's retained history.
    #[allow(dead_code)]
    pub fn command_history(&self) -> &VecDeque<CommandRecord> {
        &self.command_history
    }

    /// Process-local incarnation identity for stale command-result checks.
    pub(crate) fn instance_id(&self) -> u64 {
        self.instance_id
    }

    /// Route this pane's grid parsing back onto the event loop (the corner
    /// overlay: the kitty relay must feed text pieces at exact cursor
    /// positions). One-way in practice — a loop-fed pane stays loop-fed.
    pub fn set_loop_fed(&self, on: bool) {
        self.loop_fed
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Mark this pane as a filtered corner stream and discard its unusable
    /// per-pane byte recording. This role is explicit; `loop_fed` has other
    /// owners and is not a reliable identity signal.
    pub fn enter_corner_role(&mut self) {
        self.corner_role = true;
        self.record = None;
        self.set_loop_fed(true);
    }

    /// Attach a fresh recording ring so this pane's output is captured for
    /// time-travel replay. Called after spawn when `[replay] enabled`.
    pub fn enable_recording(&mut self, rec: crate::replay::Recording) {
        if !self.corner_role {
            self.record = Some(rec);
        }
    }

    /// This pane's recording ring, if replay is enabled — for the replay overlay
    /// to reconstruct and search past frames.
    pub fn recording(&self) -> Option<&crate::replay::Recording> {
        self.record.as_ref()
    }

    /// ms since this pane was created — the predictor's round-trip clock.
    fn predict_now_ms(&self) -> u64 {
        self.predict_clock.elapsed().as_millis() as u64
    }

    /// The screen state the predictor's safety gate reads (never predict in a
    /// full-screen/raw TUI or before echo has been confirmed on this row).
    fn predict_screen_state(&self) -> crate::predict::ScreenState {
        let (_, cols) = self.emulator.size();
        let (cur_row, cur_col) = self.emulator.cursor();
        crate::predict::ScreenState {
            alt_screen: self.emulator.alt_screen(),
            // NB: do NOT gate on bracketed-paste — bash/zsh enable DECSET 2004 at
            // the *prompt* by default, which is exactly where we want to predict.
            // application-cursor (DECCKM) is the real raw/TUI signal.
            app_mode: self.emulator.application_cursor(),
            cursor_row: cur_row as usize,
            cursor_col: cur_col as usize,
            cols: cols as usize,
        }
    }

    /// A printable keystroke is being sent: time it (for srtt) and, when the gate
    /// is open (slow link + echo-confirmed row + not a TUI), add it to the prediction
    /// overlay. Returns whether the overlay changed (caller marks the pane dirty).
    pub fn predict_key(&mut self, c: char) -> bool {
        let now = self.predict_now_ms();
        let s = self.predict_screen_state();
        let cursor = (s.cursor_row, s.cursor_col);
        if self.predictor.should_predict(&s) {
            self.predictor.on_key(c, now, cursor);
            true
        } else {
            self.predictor.note_key(now, cursor, c);
            false
        }
    }

    /// Backspace pops the last prediction; returns whether anything changed.
    pub fn predict_backspace(&mut self) -> bool {
        let had = !self.predictor.is_empty();
        self.predictor.on_backspace();
        had
    }

    /// A line was submitted / a control key pressed — flush the overlay (the
    /// server redraws). Returns whether anything was showing.
    pub fn predict_flush(&mut self) -> bool {
        let had = !self.predictor.is_empty();
        self.predictor.on_enter();
        had
    }

    /// The predicted chars to overlay at the cursor (empty when not predicting).
    pub fn predicted(&self) -> &[char] {
        self.predictor.pending()
    }

    /// Forward user input bytes to the child. Typing snaps the viewport back to
    /// the live tail (the usual terminal behavior when scrolled into history).
    ///
    /// Non-blocking: input is queued to the pane's writer thread (PTY) or relay
    /// task (Stream); a full queue / dead child returns the typed
    /// [`StdinSendError`] immediately instead of parking the event loop.
    pub fn write_input(&mut self, bytes: &[u8]) -> Result<(), StdinSendError> {
        self.write_input_owned(bytes.to_vec())
    }

    /// [`Self::write_input`] taking ownership of the buffer — the paste path
    /// builds one large chunk (`crate::pane_writer::build_paste_bytes`) and
    /// must not copy it a second time on the way into the queue.
    pub fn write_input_owned(&mut self, bytes: Vec<u8>) -> Result<(), StdinSendError> {
        let now = std::time::Instant::now();
        self.command_prompt_ready = false;
        self.last_input_at = Some(now);
        self.last_user_input_at = Some(now);
        if self.emulator.scrollback() > 0 {
            self.emulator.scroll_reset();
        }
        self.write_bytes(bytes)
    }

    /// Write a host-generated protocol reply (DA/DSR/kitty query answers) to the
    /// child: bytes WITHOUT counting as user input — a reply must not mask the
    /// querying app's own output as "keystroke echo" for the activity signal —
    /// and without snapping the viewport out of scrollback.
    pub fn write_reply(&mut self, bytes: &[u8]) -> Result<(), StdinSendError> {
        self.write_bytes(bytes.to_vec())
    }

    /// `(last_output_at, last_input_at)` for the activity output-hint publisher.
    pub fn output_stamps(&self) -> (Option<std::time::Instant>, Option<std::time::Instant>) {
        (self.last_output_at, self.last_input_at)
    }

    /// Last actual user input, excluding host writes and resize-generated redraws.
    pub fn user_input_stamp(&self) -> Option<std::time::Instant> {
        self.last_user_input_at
    }

    /// Write host-generated input without treating it as user activity.
    ///
    /// The bytes still edit the shell's input line, so the prompt is no longer
    /// untouched: a captured-command rerun must not be typed on top of them.
    pub fn write_host_input(&mut self, bytes: &[u8]) -> Result<(), StdinSendError> {
        self.command_prompt_ready = false;
        self.write_bytes(bytes.to_vec())
    }

    /// Queue `bytes` toward the child. Both transports are non-blocking and
    /// surface congestion identically: `Full` (queue/channel full — the
    /// consumer isn't keeping up) or `Closed` (writer thread / relay task
    /// gone). A dead session additionally surfaces its exit on the frames side.
    fn write_bytes(&mut self, bytes: Vec<u8>) -> Result<(), StdinSendError> {
        match &mut self.io {
            PaneIo::Pty { stdin, .. } => stdin.send(bytes),
            PaneIo::Stream { control, .. } => {
                if let Some((rows, cols)) = self.pending_resize {
                    match control.try_send(ExecControl::Resize { cols, rows }) {
                        Ok(()) => self.pending_resize = None,
                        Err(tokio_mpsc::error::TrySendError::Full(_)) => {
                            return Err(StdinSendError::Full);
                        }
                        Err(tokio_mpsc::error::TrySendError::Closed(_)) => {
                            return Err(StdinSendError::Closed);
                        }
                    }
                }

                if bytes.len() > STREAM_STDIN_CHUNK {
                    let chunk =
                        STREAM_STDIN_CHUNK.max(bytes.len().div_ceil(STREAM_STDIN_MAX_CHUNKS));
                    let n = bytes.len().div_ceil(chunk);
                    if control.capacity() < n {
                        return Err(StdinSendError::Full);
                    }
                    for chunk in bytes.chunks(chunk) {
                        match control.try_send(ExecControl::Stdin(chunk.to_vec())) {
                            Ok(()) => {}
                            Err(tokio_mpsc::error::TrySendError::Full(_)) => {
                                return Err(StdinSendError::Full);
                            }
                            Err(tokio_mpsc::error::TrySendError::Closed(_)) => {
                                return Err(StdinSendError::Closed);
                            }
                        }
                    }
                    Ok(())
                } else {
                    match control.try_send(ExecControl::Stdin(bytes)) {
                        Ok(()) => Ok(()),
                        Err(tokio_mpsc::error::TrySendError::Full(_)) => Err(StdinSendError::Full),
                        Err(tokio_mpsc::error::TrySendError::Closed(_)) => {
                            Err(StdinSendError::Closed)
                        }
                    }
                }
            }
        }
    }

    /// Resize the transport and the emulator together.
    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<()> {
        if let PaneIo::Stream { control, .. } = &self.io
            && let Some((pending_rows, pending_cols)) = self.pending_resize
            && control
                .try_send(ExecControl::Resize {
                    cols: pending_cols,
                    rows: pending_rows,
                })
                .is_ok()
        {
            self.pending_resize = None;
        }
        // No-op when the geometry is unchanged. Re-issuing the winsize would
        // SIGWINCH the child for nothing, and a stray relayout (e.g. a same-size
        // window re-configure on Wayland refocus) must not make full-screen TUIs
        // clear+redraw. Recording a no-op resize would also be pointless.
        if rows == self.rows && cols == self.cols {
            return Ok(());
        }
        match &self.io {
            PaneIo::Pty { master, .. } => {
                let Some(master) = master else {
                    return Ok(());
                };
                master
                    .resize(PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    })
                    .context("pty resize")?;
            }
            PaneIo::Stream { control, .. } => {
                match control.try_send(ExecControl::Resize { cols, rows }) {
                    Ok(()) => {}
                    Err(tokio_mpsc::error::TrySendError::Full(_)) => {
                        self.pending_resize = Some((rows, cols));
                    }
                    Err(tokio_mpsc::error::TrySendError::Closed(_)) => {}
                }
            }
        }
        self.emulator.resize(rows, cols);
        self.rows = rows;
        self.cols = cols;
        // A real resize SIGWINCHes the child, and every full-screen TUI answers
        // by clearing and redrawing — a burst of output that is *solicited* (the
        // user toggled the sidebar or resized the window) but arrives through
        // `feed` like any other. Stamping it as input puts the repaint inside the
        // existing echo-suppression window, so it can't read as "the agent is
        // working": otherwise one sidebar toggle marked every agent-bearing
        // worktree busy, and a few resizes in a row could clear a genuine
        // needs-you dot. See `agent_output::unsolicited_age`.
        self.last_input_at = Some(std::time::Instant::now());
        // Record the resize so replay re-`resize()`s the scratch emulator at the
        // right moment (geometry is part of the reconstructed grid).
        if let Some(rec) = &mut self.record {
            rec.record_resize(rows, cols, std::time::Instant::now());
        }
        Ok(())
    }

    /// The provider session id for a `Stream` pane, if the server has announced
    /// it yet (`None` for a PTY pane, or before the announcement).
    pub fn session_id(&self) -> Option<String> {
        self.session_cell.as_ref()?.lock().ok()?.clone()
    }

    /// What the relay knows about this pane's session.
    pub(crate) fn session_reach(&self) -> SessionReach {
        self.reach.get()
    }

    /// Whether the pane has not reached the saved session it was opened for. It
    /// has no state of its own then: its layout hints are still the truth.
    pub(crate) fn saved_session_unreached(&self) -> bool {
        matches!(
            self.reach.get(),
            SessionReach::Attaching | SessionReach::Unreached
        )
    }

    /// Whether a blank screen is explained by a saved session that is not
    /// reached yet, or was reached less than `grace` ago.
    pub(crate) fn awaiting_saved_session(&self, grace: std::time::Duration) -> bool {
        self.reach.awaiting_session(grace)
    }

    /// This pane's persistable provider session (`provider` + sandbox `id` +
    /// announced `session`), for reattach on restart. `None` for a PTY pane or a
    /// `Stream` pane whose session id hasn't been announced yet.
    pub fn provider_session(&self) -> Option<crate::session::ProviderSession> {
        let PaneIo::Stream {
            provider,
            sandbox_id,
            ..
        } = &self.io
        else {
            return None;
        };
        let session = self.session_id()?;
        Some(crate::session::ProviderSession {
            provider: provider.clone(),
            id: sandbox_id.clone(),
            session,
        })
    }

    /// Build a `Stream` pane around a ready control channel, for tests that drive
    /// the relay directly (no provider/socket).
    #[cfg(test)]
    pub(crate) fn test_stream(
        control: tokio_mpsc::Sender<ExecControl>,
        rows: u16,
        cols: u16,
    ) -> Self {
        Self {
            instance_id: next_pane_instance_id(),
            io: PaneIo::Stream {
                control,
                provider: "sprites".into(),
                sandbox_id: "test".into(),
            },
            emulator: Box::new(AlacrittyEmulator::new(rows, cols, 10_000)),
            rows,
            cols,
            program: "shell".into(),
            history: HistoryBuffer::new(10_000),
            history_partial: Vec::new(),
            clipboard: crate::queries::clipboard::Clipboard::default(),
            query_parser: crate::queries::QueryParser::default(),
            history_stripper: AnsiStripper::default(),
            command_mark_parser: Osc133Parser::default(),
            command_capture_stripper: AnsiStripper::default(),
            command_capture: None,
            command_history: VecDeque::new(),
            next_command_run_id: 1,
            command_integration_seen: false,
            command_prompt_ready: false,
            pid: None,
            child_process: None,
            pending_relaunch: None,
            session_cell: Some(Arc::new(Mutex::new(None))),
            detach_on_drop: Some(Arc::new(std::sync::atomic::AtomicBool::new(false))),
            _relay_lifetime: None,
            pid_cell: Some(Arc::new(std::sync::atomic::AtomicU32::new(0))),
            reach: Arc::new(ReachCell::new(SessionReach::Live)),
            fallback_restore: None,
            lost_to_outage: false,
            in_process_fallback: None,
            predictor: crate::predict::Predictor::new(),
            predict_clock: std::time::Instant::now(),
            record: None,
            corner_role: false,
            loop_fed: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            last_output_at: None,
            last_input_at: None,
            last_user_input_at: None,
            replay_until: None,
            pending_resize: None,
        }
    }

    /// Test-only daemon-shaped stream with an already-known session id. This
    /// models the attach result without starting a relay or touching a socket.
    #[cfg(test)]
    pub(crate) fn test_daemon_stream(
        control: tokio_mpsc::Sender<ExecControl>,
        session: String,
        rows: u16,
        cols: u16,
    ) -> Self {
        let mut pane = Self::test_stream(control, rows, cols);
        let control = match &pane.io {
            PaneIo::Stream { control, .. } => control.clone(),
            PaneIo::Pty { .. } => unreachable!("test stream is always a stream"),
        };
        pane.io = PaneIo::Stream {
            control,
            provider: "daemon".into(),
            sandbox_id: "test-daemon".into(),
        };
        pane.session_cell = Some(Arc::new(Mutex::new(Some(session))));
        pane
    }

    #[allow(dead_code)]
    pub fn size(&self) -> (u16, u16) {
        (self.rows, self.cols)
    }

    pub fn emulator(&self) -> &dyn PaneEmulator {
        self.emulator.as_ref()
    }

    pub fn emulator_mut(&mut self) -> &mut dyn PaneEmulator {
        self.emulator.as_mut()
    }

    /// The last `n` lines of this pane's plain-text history, newline-joined
    /// (ANSI already stripped by the history ring). Empty when `n` is 0 or the
    /// pane has produced no output. Captured at persist time for the session
    /// snapshot; trailing blank lines are trimmed so a restored pane doesn't
    /// repaint a wall of emptiness.
    pub fn history_tail(&self, n: usize) -> String {
        if n == 0 {
            return String::new();
        }
        if let Some(lines) = self.emulator.scrollback_text(n, true) {
            return lines.join("\n");
        }
        if self.history.is_empty() {
            return String::new();
        }
        let total = self.history.len();
        let start = total.saturating_sub(n);
        let mut lines: Vec<&str> = (start..total).filter_map(|i| self.history.get(i)).collect();
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }

    /// Repaint captured scrollback into the emulator on restore, so a resurrected
    /// pane shows its recent history before the (fresh) shell produces new output.
    /// The text is fed straight to the emulator (CRLF-normalized) — it is context,
    /// not live output, so it is neither re-recorded into the history ring nor the
    /// replay tap. No-op on empty text.
    pub fn repaint_scrollback(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        // Newlines in the stored tail are bare '\n'; a terminal needs CRLF to
        // return the cursor to column 0, and a trailing CRLF so the live prompt
        // starts on its own line below the restored history.
        let mut bytes = text.replace('\n', "\r\n").into_bytes();
        bytes.extend_from_slice(b"\r\n");
        self.emulator.advance(&bytes);
    }

    /// Scroll the pane's viewport into/out of scrollback history.
    pub fn scroll_up(&mut self, n: usize) {
        self.emulator.scroll_up(n);
    }
    pub fn scroll_down(&mut self, n: usize) {
        self.emulator.scroll_down(n);
    }
}

/// Inspect a pane foreground process away from the event loop when possible.
pub(crate) fn foreground_program_for_pid(mut pid: u32) -> Option<String> {
    /// Deep enough for `shell → wrapper → shell → agent` with room to spare;
    /// shallow enough that a runaway tree can't cost a visible pause, and a
    /// bound rather than a `while` so a pathological tree can't spin.
    const MAX_DEPTH: usize = 8;

    for _ in 0..MAX_DEPTH {
        let child = proc::foreground_child(pid)?;
        let name = program_stem(&proc::cmdline(child)?)?;
        if is_interactive_shell(&name) || is_runtime_wrapper(&name) {
            pid = child;
            continue;
        }
        return Some(name);
    }
    None
}

/// The `Stream` pane's relay task (runs on the host runtime): open or reattach the
/// provider exec session, then bridge it to the shared `PaneEvent` channel — the
/// exact contract the PTY reader thread fulfills, so the event loop is blind to
/// which transport a pane uses. Forwards stdin/resize from `ctrl_rx`, publishes
/// the announced session id into `session_cell`, and ends on exit/close/drop.
/// How a single [`relay_session_pending`] ended — drives reconnect vs propagate.
#[derive(Debug, PartialEq, Eq)]
enum SessionEnd {
    /// The server reported a command exit (terminal — propagate it).
    Exited(i32),
    /// The socket dropped without an exit; `progressed` = forwarded any output
    /// this session (resets the reconnect budget).
    Dropped { progressed: bool },
    /// The pane was dropped (its control channel closed) — stop, no exit event.
    PaneGone,
}

/// Max consecutive reconnects that make no progress before giving up. Sized for
/// the remote resume-on-return path: a suspend-idle sandbox (e.g. a parked
/// machine0 VM) can need several reattach/reopen rounds — each gated on the VM
/// actually coming back — before a working shell is restored, so too small a
/// budget kills a merely-parked pane. The exponential, capped backoff
/// (`reconnect_backoff_ms`) keeps the total bounded (~13s across 6 tries) so a
/// permanently-dead session still exits rather than spinning forever.
const MAX_DEAD_RECONNECTS: u32 = 6;

/// Only output that arrives at least this long after a (re)attach counts as
/// real "progress" for the reconnect budget. Attach replays scrollback / a
/// screen snapshot immediately (see `pane_source.rs`), so counting the replay
/// burst as progress would reset `dead` to 0 forever and defeat
/// `MAX_DEAD_RECONNECTS` for any session with history — a flapping socket would
/// spin `attach → replay → drop → attach` with no give-up path. Requiring
/// output *past the replay window* means a replay-then-drop session still
/// increments `dead` and eventually exits via the bounded path.
const PROGRESS_GRACE_MS: u64 = 500;

/// Base backoff before a reconnect attempt; grows `2^dead`, capped at
/// `RECONNECT_BACKOFF_CAP`. Spaces out reattaches so a half-broken socket
/// (accepts-then-resets) can't spin the loop / re-flood the pane with replayed
/// scrollback at full speed.
const RECONNECT_BACKOFF_BASE_MS: u64 = 250;
const RECONNECT_BACKOFF_CAP_MS: u64 = 5_000;

/// Backoff for the `dead`-th consecutive no-progress reconnect: `base·2^dead`,
/// capped. Pure so it's unit-testable.
fn reconnect_backoff_ms(dead: u32) -> u64 {
    RECONNECT_BACKOFF_BASE_MS
        .saturating_mul(1u64 << dead.min(20))
        .min(RECONNECT_BACKOFF_CAP_MS)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn relay_exec(
    id: u32,
    source: Arc<dyn crate::pane_source::ExecSource>,
    provider_name: String,
    sandbox_id: String,
    open: ExecOpen,
    tx: tokio_mpsc::Sender<PaneEvent>,
    waker: Option<TerminalWaker>,
    ctrl_rx: tokio_mpsc::Receiver<ExecControl>,
    session_cell: Arc<Mutex<Option<String>>>,
    detach_on_drop: Arc<std::sync::atomic::AtomicBool>,
    pid_cell: Arc<std::sync::atomic::AtomicU32>,
) {
    relay_exec_owned(
        id,
        source,
        provider_name,
        sandbox_id,
        open,
        tx,
        waker,
        ctrl_rx,
        session_cell,
        detach_on_drop,
        pid_cell,
        Arc::new(ReachCell::new(SessionReach::Live)),
        None,
        None,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
#[tracing::instrument(
    target = "thegn::frame",
    name = "native_pane",
    skip_all,
    fields(pane = id, provider = %provider_name)
)]
async fn relay_exec_owned(
    id: u32,
    source: Arc<dyn crate::pane_source::ExecSource>,
    provider_name: String,
    sandbox_id: String,
    open: ExecOpen,
    tx: tokio_mpsc::Sender<PaneEvent>,
    waker: Option<TerminalWaker>,
    mut ctrl_rx: tokio_mpsc::Receiver<ExecControl>,
    session_cell: Arc<Mutex<Option<String>>>,
    detach_on_drop: Arc<std::sync::atomic::AtomicBool>,
    pid_cell: Arc<std::sync::atomic::AtomicU32>,
    reach: Arc<ReachCell>,
    request_id: Option<crate::perf_timing::PaneRequestId>,
    mut owner_gone: Option<tokio::sync::oneshot::Receiver<()>>,
) {
    let wake = || {
        if let Some(w) = &waker {
            let _ = w.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    };
    let (initial_open, initial_attach, cols, rows, mut reopen_spec, mut deferred_fallback) =
        match open {
            ExecOpen::Open(spec) => (
                Some(spec.clone()),
                None,
                spec.cols,
                spec.rows,
                Some(spec),
                None,
            ),
            ExecOpen::Attach {
                session,
                cols,
                rows,
                fallback,
            } => {
                let (prepared, deferred) = match fallback {
                    ExecFallback::Prepared(spec) => (Some(spec), None),
                    ExecFallback::Deferred(resolve) => (None, Some(resolve)),
                };
                (None, Some(session), cols, rows, prepared, deferred)
            }
        };
    let is_attach = initial_attach.is_some();
    // The attach ran out of retries without proof that the session is gone.
    let mut attach_exhausted = false;
    let bridge_started = request_id
        .filter(|_| crate::perf::enabled())
        .map(|_| Instant::now());
    if let Some(request_id) = request_id {
        crate::perf_timing::pane_request_phase(request_id, "bridge_open_start", None);
    }
    tracing::debug!(
        target: "thegn::sandbox",
        provider = %provider_name, sandbox = %sandbox_id, %cols, %rows,
        attach = is_attach,
        "native exec: opening interactive session"
    );
    source.share_pid_cell(&pid_cell);
    let mut fell_back = false;
    let persistent = source.outlives_outage();
    // The exit reported when the start fails. It has no code when the session
    // may still be running, so that the pane's leaf and record are kept.
    let mut failed_exit = Some(1);
    let opened = if let Some(spec) = initial_open {
        source.open(&spec).await
    } else if let Some(session) = initial_attach {
        let first_policy = if persistent {
            crate::pane_recovery::Policy::probe()
        } else {
            crate::pane_recovery::Policy::default()
        };
        let mut recovery = crate::pane_recovery::recover(
            source.as_ref(),
            &session,
            cols,
            rows,
            &ctrl_rx,
            first_policy,
        )
        .await;
        let outage = persistent
            && match &recovery {
                crate::pane_recovery::Recovery::Exhausted(error) => {
                    !crate::pane_recovery::is_permanent(error)
                }
                _ => false,
            };
        if outage {
            // Say so before waiting out the outage: a pane that stays blank
            // looks like a hung login shell, which the startup watchdog
            // replaces. The attach snapshot repaints over this line.
            let notice = b"\r\n[remote host unreachable; retrying until it answers]\r\n";
            let _ = tx.send(PaneEvent::Output(id, notice.to_vec())).await; // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            wake();
            recovery = crate::pane_recovery::recover(
                source.as_ref(),
                &session,
                cols,
                rows,
                &ctrl_rx,
                crate::pane_recovery::Policy::for_outage(true),
            )
            .await;
        }
        match recovery {
            crate::pane_recovery::Recovery::Attached(session) => Ok(session),
            crate::pane_recovery::Recovery::Absent => {
                reach.set(SessionReach::Gone);
                tracing::warn!(
                    target: "thegn::sandbox", pane = id, sandbox = %sandbox_id, session = %session,
                    "persisted session is authoritatively absent; opening a FRESH session (the previous shell's state is gone)"
                );
                report_daemon_outage(id, source.as_ref(), &tx).await;
                wake();
                // Prepare a replacement only after this exact session is known absent.
                let spec = if let Some(spec) = reopen_spec.as_ref() {
                    Ok(spec.clone())
                } else if let Some(resolve) = deferred_fallback.take() {
                    match crate::pane_recovery::cancellable(resolve(), &ctrl_rx).await {
                        Some(result) => result,
                        None => {
                            crate::pane_recovery::close_owned(
                                source.as_ref(),
                                Some(session),
                                detach_on_drop.load(std::sync::atomic::Ordering::Relaxed),
                            )
                            .await;
                            return;
                        }
                    }
                } else {
                    Err(anyhow::anyhow!("attach fallback was already consumed"))
                };
                match spec {
                    Ok(spec) => {
                        reopen_spec = Some(spec.clone());
                        match source.open(&spec).await {
                            Ok(session) => {
                                fell_back = true;
                                Ok(session)
                            }
                            Err(error) => Err(error),
                        }
                    }
                    Err(error) => Err(error),
                }
            }
            crate::pane_recovery::Recovery::Cancelled => {
                if let Some(request_id) = request_id {
                    crate::perf_timing::pane_request_phase(request_id, "bridge_cancelled", None);
                }
                crate::pane_recovery::close_owned(
                    source.as_ref(),
                    Some(session),
                    detach_on_drop.load(std::sync::atomic::Ordering::Relaxed),
                )
                .await;
                return;
            }
            crate::pane_recovery::Recovery::Exhausted(error) => {
                tracing::warn!(target: "thegn::sandbox", pane = id, session = %session, %error,
                    "session recovery exhausted without authoritative absence; refusing to open a duplicate shell");
                attach_exhausted = true;
                reach.set(SessionReach::Unreached);
                // Keep the dead leaf and session record: an exhausted attach
                // cannot prove the remote session stopped.
                failed_exit = None;
                Err(error)
            }
        }
    } else {
        Err(anyhow::anyhow!("pane open state was empty"))
    };
    if let Some(request_id) = request_id {
        crate::perf_timing::pane_request_phase(
            request_id,
            "bridge_open_complete",
            bridge_started.map(|started| started.elapsed().as_micros() as u64),
        );
    }
    let mut session = match opened {
        Ok(s) => {
            source.report_health(true);
            s
        }
        Err(e) => {
            // Mark the provider unhealthy so `exec=auto` panes fall back to the
            // CLI during the cooldown; surface the failure + the exit. An
            // exhausted attach must not trigger CLI fallback beside a session
            // that may still be alive.
            if !attach_exhausted {
                source.report_health(false);
            }
            if !is_attach
                && e.downcast_ref::<crate::daemon::client::DaemonUnreachable>()
                    .is_some()
            {
                // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                let _ = tx
                    .send(PaneEvent::DaemonOpenFailed(id, format!("{e:#}")))
                    .await;
                wake();
                return;
            }
            // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            let _ = tx
                .send(PaneEvent::Output(
                    id,
                    format!("\r\n[native exec failed: {e}]\r\n").into_bytes(),
                ))
                .await;
            wake();
            let _ = tx.send(PaneEvent::Exit(id, failed_exit)).await; // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            wake();
            return;
        }
    };

    if fell_back {
        let _ = tx.send(PaneEvent::SessionFallback(id)).await; // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        wake();
    }

    // Reconnect loop: a transient socket drop with a known session id reattaches
    // (replaying scrollback). Bounded so a permanently-dead session still exits,
    // except for a source that outlives an outage: its session is still running,
    // so only proven absence, a permanent error or a close ends the retries.
    let mut dead = 0u32;
    let mut pending_control = None;
    let mut current_size = (cols, rows);
    // The session id whose child pid `pid_cell` currently describes.
    let mut pid_sid: Option<String> = None;
    loop {
        // Publish the (re)connected session's local child pid, when the source
        // knows it (the pane daemon) — persist-time cwd/cmd capture reads it.
        // The daemon adapter announces the id at construction, so it's already
        // in the watch here; provider sources just answer `None`. (Bound
        // before the await: the watch's borrow guard is !Send.)
        let sid_now = session.session_id.borrow().clone();
        let pid = match &sid_now {
            Some(sid) => source.session_pid(sid).await,
            None => None,
        };
        // A reattach to the same session keeps a known pid through a failed
        // lookup, but a DIFFERENT session (a fresh reopen) must never inherit
        // the previous child's pid: that process is gone, its pid can be
        // recycled, and a worktree delete would signal its group.
        if pid.is_some() || sid_now != pid_sid {
            pid_cell.store(pid.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
            pid_sid = sid_now;
        }
        reach.set(SessionReach::Live);
        match relay_session_pending(
            id,
            session,
            &tx,
            waker.as_ref(),
            &mut ctrl_rx,
            &session_cell,
            std::time::Duration::from_millis(PROGRESS_GRACE_MS),
            &mut pending_control,
            &mut current_size,
            &mut owner_gone,
        )
        .await
        {
            SessionEnd::Exited(code) => {
                // INFO: distinguishes "the child really exited" from the
                // relay giving up (the warn below) when diagnosing a pane
                // that restarted itself.
                tracing::info!(
                    target: "thegn::sandbox",
                    pane = id, sandbox = %sandbox_id, code,
                    "exec session exited (command returned)"
                );
                let _ = tx.send(PaneEvent::Exit(id, Some(code))).await; // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                wake();
                return;
            }
            SessionEnd::PaneGone => {
                // The pane was dropped. Unless it was marked detached (quit
                // keeps center-tree panes running), this is an explicit close:
                // kill the server-side session so it can't leak a live
                // process into a relay lease. Best-effort — the daemon also
                // reaps on its own terms.
                let sid = session_cell.lock().ok().and_then(|cell| cell.clone());
                crate::pane_recovery::close_owned(
                    source.as_ref(),
                    sid,
                    detach_on_drop.load(std::sync::atomic::Ordering::Relaxed),
                )
                .await;
                return;
            }
            SessionEnd::Dropped { progressed } => {
                dead = if progressed { 0 } else { dead + 1 };
                tracing::debug!(
                    target: "thegn::sandbox",
                    pane = id, sandbox = %sandbox_id, progressed, dead,
                    "exec session dropped (socket closed, no exit); reconnecting"
                );
                // The reattach/reopen ladder. Each failed REOPEN round spends
                // one unit of the `dead` budget and tries again: a parked
                // sandbox may need several rounds before an open succeeds, so
                // one failed open must not end the pane while budget remains.
                let next = loop {
                    if dead >= MAX_DEAD_RECONNECTS && !persistent {
                        break None;
                    }
                    // Back off before reconnecting: a half-broken socket
                    // (accepts-then-resets) must not spin the loop / re-flood
                    // the pane with replayed scrollback at full speed. Grows
                    // with `dead`, capped. `dead == 0` (a genuinely progressing
                    // session that just blipped) waits the base interval.
                    let backoff = reconnect_backoff_ms(dead);
                    if !crate::pane_recovery::backoff(
                        std::time::Duration::from_millis(backoff),
                        &ctrl_rx,
                    )
                    .await
                    {
                        let sid = session_cell.lock().ok().and_then(|cell| cell.clone());
                        crate::pane_recovery::close_owned(
                            source.as_ref(),
                            sid,
                            detach_on_drop.load(std::sync::atomic::Ordering::Relaxed),
                        )
                        .await;
                        return;
                    }
                    let sid = session_cell.lock().ok().and_then(|c| c.clone());
                    let may_reopen = if let Some(sid) = &sid {
                        match crate::pane_recovery::recover(
                            source.as_ref(),
                            sid,
                            current_size.0,
                            current_size.1,
                            &ctrl_rx,
                            crate::pane_recovery::Policy::for_outage(persistent),
                        )
                        .await
                        {
                            crate::pane_recovery::Recovery::Attached(s) => {
                                tracing::debug!(target: "thegn::sandbox", pane = id, "reattached exec session");
                                // A resize the dead stream never took is
                                // `current_size`, which the attach delivered.
                                if matches!(pending_control, Some(ExecControl::Resize { .. })) {
                                    pending_control = None;
                                }
                                let _ = tx.send(PaneEvent::Reattached(id)).await; // best-effort: pane may be gone
                                wake();
                                break Some(s);
                            }
                            crate::pane_recovery::Recovery::Absent => {
                                // The old session's process is gone. Clear its
                                // pid before any fresh-open await, so delete
                                // cannot signal a recycled process group while
                                // recovery is in flight or has exhausted.
                                pid_cell.store(0, std::sync::atomic::Ordering::Relaxed);
                                // The loss is final whatever the reopen does.
                                report_daemon_outage(id, source.as_ref(), &tx).await;
                                reach.set(SessionReach::Gone);
                                wake();
                                true
                            }
                            crate::pane_recovery::Recovery::Cancelled => {
                                crate::pane_recovery::close_owned(
                                    source.as_ref(),
                                    Some(sid.clone()),
                                    detach_on_drop.load(std::sync::atomic::Ordering::Relaxed),
                                )
                                .await;
                                return;
                            }
                            crate::pane_recovery::Recovery::Exhausted(error) => {
                                tracing::warn!(target: "thegn::sandbox", pane = id, %error,
                                    "session reattachment gave up without proof of absence");
                                false
                            }
                        }
                    } else {
                        false
                    };
                    // 2. Reattach failed — the session is genuinely gone (the
                    //    sandbox was suspended/restarted). Open a FRESH exec: this
                    //    resumes the sandbox and restores a working shell (a new
                    //    shell process; fs/cwd preserved). This is the
                    //    "suspend-idle, recover-on-return" path so a backgrounded
                    //    remote pane never becomes a permanently dead shell.
                    if may_reopen
                        && reopen_spec.is_none()
                        && let Some(resolve) = deferred_fallback.take()
                    {
                        match crate::pane_recovery::cancellable(resolve(), &ctrl_rx).await {
                            Some(Ok(spec)) => reopen_spec = Some(spec),
                            Some(Err(error)) => tracing::warn!(
                                target: "thegn::sandbox",
                                pane = id,
                                %error,
                                "could not resolve fresh exec fallback"
                            ),
                            None => {
                                crate::pane_recovery::close_owned(
                                    source.as_ref(),
                                    sid.clone(),
                                    detach_on_drop.load(std::sync::atomic::Ordering::Relaxed),
                                )
                                .await;
                                return;
                            }
                        }
                    }
                    let Some(spec) = reopen_spec.as_ref().filter(|_| may_reopen) else {
                        break None;
                    };
                    let mut spec = spec.clone();
                    spec.cols = current_size.0;
                    spec.rows = current_size.1;
                    match source.open(&spec).await {
                        Ok(s) => {
                            tracing::debug!(
                                target: "thegn::sandbox",
                                pane = id, sandbox = %sandbox_id,
                                "re-opened a FRESH exec session (resumed the sandbox)"
                            );
                            source.report_health(true);
                            // A later transport loss is about this session,
                            // not the absent one it replaced.
                            reach.replaced();
                            // A rerun queued during recovery belongs to the
                            // dead shell. Never replay it into this fresh one.
                            if !discard_recovery_stdin(
                                &mut pending_control,
                                &mut ctrl_rx,
                                &mut current_size,
                            ) {
                                let sid = s.session_id.borrow().clone();
                                crate::pane_recovery::close_owned(
                                    source.as_ref(),
                                    sid,
                                    detach_on_drop.load(std::sync::atomic::Ordering::Relaxed),
                                )
                                .await;
                                return;
                            }
                            // The reopen is a DEGRADE, not a resume: the fresh
                            // session is a new shell process that may print
                            // nothing forever (cold rc eval / rc hang). Announce
                            // it so the loop records the degrade and watchdogs
                            // the blank pane — the same notification the initial
                            // attach-degrade sends above. Not sent when the open
                            // FAILS: the exhausted-ladder error husk below owns
                            // that shape.
                            let _ = tx.send(PaneEvent::SessionFallback(id)).await;
                            wake();
                            break Some(s);
                        }
                        Err(error) => {
                            // Same health feedback as a failed initial open, so
                            // `exec=auto` panes fall back during the cooldown.
                            source.report_health(false);
                            if error
                                .downcast_ref::<crate::daemon::client::DaemonUnreachable>()
                                .is_some()
                            {
                                // The local daemon died and could not be
                                // restarted. No session was created, so the
                                // loop may respawn the pane in-process under
                                // the same id, which keeps its split leaf.
                                let failed = PaneEvent::DaemonOpenFailed(id, format!("{error:#}"));
                                if tx.send(failed).await.is_err() {
                                    tracing::debug!(target: "thegn::daemon", pane = id, "event loop gone before the daemon failure was reported");
                                }
                                wake();
                                return;
                            }
                            if !source.retry_open_after_error(&error) {
                                tracing::warn!(
                                    target: "thegn::sandbox",
                                    pane = id, sandbox = %sandbox_id, dead, %error,
                                    "fresh exec open outcome is unknown; refusing to retry"
                                );
                                break None;
                            }
                            dead += 1;
                            tracing::warn!(
                                target: "thegn::sandbox",
                                pane = id, sandbox = %sandbox_id, dead, %error,
                                "re-opening a fresh exec session failed; retrying"
                            );
                        }
                    }
                };
                if let Some(s) = next {
                    session = s;
                    continue;
                }
                tracing::warn!(
                    target: "thegn::sandbox",
                    pane = id, sandbox = %sandbox_id, dead,
                    "exec session gone after reconnect attempts; pane exits"
                );
                reach.lose();
                let _ = tx.send(PaneEvent::Exit(id, None)).await; // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                wake();
                return;
            }
        }
    }
}

/// Tell the loop which daemon outage took this pane's session, if one did.
async fn report_daemon_outage(
    id: u32,
    source: &dyn crate::pane_source::ExecSource,
    tx: &tokio_mpsc::Sender<PaneEvent>,
) {
    if let Some(outage) = source.take_daemon_outage()
        && tx.send(PaneEvent::DaemonOutage(id, outage)).await.is_err()
    {
        tracing::debug!(target: "thegn::daemon", pane = id, "event loop gone before the daemon outage was reported");
    }
}

#[allow(clippy::too_many_arguments)]
async fn relay_exec_owned_with_secret(
    id: u32,
    source: Arc<dyn crate::pane_source::ExecSource>,
    provider_name: String,
    sandbox_id: String,
    open: ExecOpen,
    tx: tokio_mpsc::Sender<PaneEvent>,
    waker: Option<TerminalWaker>,
    ctrl_rx: tokio_mpsc::Receiver<ExecControl>,
    session_cell: Arc<Mutex<Option<String>>>,
    detach_on_drop: Arc<std::sync::atomic::AtomicBool>,
    pid_cell: Arc<std::sync::atomic::AtomicU32>,
    reach: Arc<ReachCell>,
    request_id: Option<crate::perf_timing::PaneRequestId>,
    owner_gone: Option<tokio::sync::oneshot::Receiver<()>>,
    secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
) {
    relay_exec_owned(
        id,
        source,
        provider_name,
        sandbox_id,
        open,
        tx,
        waker,
        ctrl_rx,
        session_cell,
        detach_on_drop,
        pid_cell,
        reach,
        request_id,
        owner_gone,
    )
    .await;
    drop(secret_env_file);
}

/// Bridge an already-open [`ExecSession`] to the pane's `PaneEvent` channel until
/// it exits/closes or the pane is dropped, returning *why* it ended (so the
/// caller can reconnect on a transient drop). Split out from [`relay_exec`] so
/// it's unit-testable with a hand-built session (no live socket).
#[cfg(test)]
async fn relay_session(
    id: u32,
    session: ExecSession,
    tx: &tokio_mpsc::Sender<PaneEvent>,
    waker: Option<&TerminalWaker>,
    ctrl_rx: &mut tokio_mpsc::Receiver<ExecControl>,
    session_cell: &Arc<Mutex<Option<String>>>,
    // Output within this window of (re)attach is treated as the scrollback
    // replay burst and does NOT count as progress — see `PROGRESS_GRACE_MS`.
    progress_grace: std::time::Duration,
) -> SessionEnd {
    relay_session_pending(
        id,
        session,
        tx,
        waker,
        ctrl_rx,
        session_cell,
        progress_grace,
        &mut None,
        &mut (0, 0),
        &mut None,
    )
    .await
}

async fn pane_owner_gone(owner: &mut Option<tokio::sync::oneshot::Receiver<()>>) {
    match owner {
        Some(receiver) => {
            receiver.await.ok(); // best-effort: both an explicit signal and sender drop mean the pane owner is gone
        }
        None => std::future::pending().await,
    }
}

/// Drop input queued for the dead shell before a fresh shell is installed.
/// Resize is retained as pane state so the next session can be sized normally.
fn discard_recovery_stdin(
    pending: &mut Option<ExecControl>,
    controls: &mut tokio_mpsc::Receiver<ExecControl>,
    current_size: &mut (u16, u16),
) -> bool {
    if matches!(pending.as_ref(), Some(ExecControl::Stdin(_))) {
        *pending = None;
    }
    loop {
        match controls.try_recv() {
            Ok(ExecControl::Resize { cols, rows }) => {
                *current_size = (cols, rows);
                *pending = Some(ExecControl::Resize { cols, rows });
            }
            Ok(ExecControl::Stdin(_)) => {}
            Ok(ExecControl::Close) | Err(tokio_mpsc::error::TryRecvError::Disconnected) => {
                return false;
            }
            Err(tokio_mpsc::error::TryRecvError::Empty) => return true,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn relay_session_pending(
    id: u32,
    session: ExecSession,
    tx: &tokio_mpsc::Sender<PaneEvent>,
    waker: Option<&TerminalWaker>,
    ctrl_rx: &mut tokio_mpsc::Receiver<ExecControl>,
    session_cell: &Arc<Mutex<Option<String>>>,
    progress_grace: std::time::Duration,
    pending_control: &mut Option<ExecControl>,
    current_size: &mut (u16, u16),
    owner_gone: &mut Option<tokio::sync::oneshot::Receiver<()>>,
) -> SessionEnd {
    let wake = || {
        if let Some(w) = waker {
            let _ = w.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    };
    let ExecSession {
        mut frames,
        control,
        mut session_id,
    } = session;

    // Seed from the CURRENT watch value: a watch's initial value is born
    // "seen", so `changed()` below never fires for a source that announces
    // the id at construction (the pane daemon's adapter) — only for one that
    // sends it later (providers). Without this the daemon sid never reached
    // `session_cell`: sessions weren't persisted for reattach, and the
    // close-time kill had no id to kill.
    let mut sid_done = false;
    if let Some(sid) = session_id.borrow().clone()
        && let Ok(mut cell) = session_cell.lock()
    {
        *cell = Some(sid);
        sid_done = true;
    }
    let started = std::time::Instant::now();
    let mut progressed = false;
    loop {
        if ctrl_rx.is_closed() {
            return SessionEnd::PaneGone;
        }
        tokio::select! {
            _ = pane_owner_gone(owner_gone) => return SessionEnd::PaneGone,
            frame = frames.recv() => match frame {
                Some(ExecFrame::Stdout(b)) => {
                    tokio::select! {
                        _ = pane_owner_gone(owner_gone) => return SessionEnd::PaneGone,
                        result = tx.send(PaneEvent::Output(id, b)) => {
                            if result.is_err() { return SessionEnd::PaneGone; }
                        }
                    }
                    // Only output past the replay window counts as progress, so
                    // a session that just replays scrollback and drops still
                    // increments the reconnect budget instead of resetting it.
                    if started.elapsed() >= progress_grace {
                        progressed = true;
                    }
                    wake();
                }
                Some(ExecFrame::Exit(code)) => return SessionEnd::Exited(code),
                None => return SessionEnd::Dropped { progressed },
            },
            ctrl = ctrl_rx.recv(), if pending_control.is_none() => match ctrl {
                Some(c) => {
                    if let ExecControl::Resize { cols, rows } = &c {
                        *current_size = (*cols, *rows);
                    }
                    *pending_control = Some(c);
                }
                None => return SessionEnd::PaneGone, // pane dropped
            },
            permit = control.reserve(), if pending_control.is_some() => match permit {
                Ok(permit) => {
                    if let Some(control) = pending_control.take() {
                        permit.send(control);
                    }
                }
                Err(_) => return SessionEnd::Dropped { progressed },
            },
            res = session_id.changed(), if !sid_done => {
                match res {
                    Ok(()) => {
                        if let Some(sid) = session_id.borrow().clone()
                            && let Ok(mut cell) = session_cell.lock()
                        {
                            *cell = Some(sid);
                            sid_done = true; // announced once; stop watching
                        }
                    }
                    Err(_) => sid_done = true, // sender gone
                }
            }
        }
    }
}

/// Block (with a deadline) draining `rx` into the pane until the child exits or
/// the deadline passes. Test/helper for headless round-trips; the interactive
/// loop drains the same channel via `try_recv`.
#[allow(dead_code)]
pub fn drain_until_exit(
    pane: &mut PtyPane,
    rx: &mut tokio_mpsc::Receiver<PaneEvent>,
    deadline_ms: u64,
) -> bool {
    use std::time::{Duration, Instant};
    use tokio_mpsc::error::TryRecvError;
    let start = Instant::now();
    // Poll with `try_recv` + a short sleep rather than `blocking_recv()`: the
    // latter parks with no timeout, so a wedged child that stops producing
    // events without exiting would hang the caller forever (the deadline checks
    // only ran BETWEEN messages). This bounds the wait to `deadline_ms`.
    loop {
        if start.elapsed().as_millis() as u64 >= deadline_ms {
            return false;
        }
        match rx.try_recv() {
            Ok(PaneEvent::Output(_, b)) => pane.feed(&b),
            Ok(PaneEvent::Exit(..)) => return true,
            Ok(PaneEvent::DaemonOpenFailed(..)) => return true,
            Ok(PaneEvent::Reattached(_)) => pane.mark_output_solicited(),
            Ok(PaneEvent::SessionFallback(_) | PaneEvent::DaemonOutage(..)) => {}
            Err(TryRecvError::Disconnected) => return false,
            Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn unsent_control_survives_stream_failure_and_is_delivered_once() {
        let (events, _events_rx) = tokio_mpsc::channel(8);
        let (input, mut inputs) = tokio_mpsc::channel(8);
        let bytes = ExecControl::Stdin(b"retained-input".to_vec());
        input.send(bytes.clone()).await.unwrap();
        let (_frames_tx, frames) = tokio_mpsc::channel(8);
        let (failed_control, failed_rx) = tokio_mpsc::channel(1);
        drop(failed_rx);
        let (_sid_tx, session_id) = tokio::sync::watch::channel(Some("same-id".to_string()));
        let cell = Arc::new(Mutex::new(None));
        let mut pending = None;
        let mut current_size = (80, 24);
        let mut owner_gone = None;
        let ended = relay_session_pending(
            1,
            ExecSession {
                frames,
                control: failed_control,
                session_id,
            },
            &events,
            None,
            &mut inputs,
            &cell,
            Duration::ZERO,
            &mut pending,
            &mut current_size,
            &mut owner_gone,
        )
        .await;
        assert!(matches!(ended, SessionEnd::Dropped { .. }));
        assert_eq!(pending, Some(bytes.clone()));

        let (_frames_tx2, frames) = tokio_mpsc::channel(8);
        let (control, mut received) = tokio_mpsc::channel(8);
        let (_sid_tx2, session_id) = tokio::sync::watch::channel(Some("same-id".to_string()));
        let (ended, delivered) = tokio::join!(
            relay_session_pending(
                1,
                ExecSession {
                    frames,
                    control,
                    session_id
                },
                &events,
                None,
                &mut inputs,
                &cell,
                Duration::ZERO,
                &mut pending,
                &mut current_size,
                &mut owner_gone,
            ),
            async {
                let delivered = received.recv().await;
                drop(input);
                delivered
            },
        );
        assert_eq!(delivered, Some(bytes));
        assert!(matches!(ended, SessionEnd::PaneGone));
        assert!(pending.is_none());
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn reconnect_uses_latest_resize_already_sent_to_previous_stream() {
        struct ResizeSource {
            initial: Mutex<Option<ExecSession>>,
            next: Mutex<Option<ExecSession>>,
            sizes: Mutex<Vec<(u16, u16)>>,
            attached: tokio::sync::Notify,
        }
        impl crate::pane_source::ExecSource for ResizeSource {
            fn open<'a>(
                &'a self,
                _: &'a thegn_svc::provider::ExecSpec,
            ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
                Box::pin(async move {
                    Ok(self
                        .initial
                        .lock()
                        .unwrap()
                        .take()
                        .expect("only one initial open"))
                })
            }
            fn attach<'a>(
                &'a self,
                id: &'a str,
                cols: u16,
                rows: u16,
            ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
                Box::pin(async move {
                    assert_eq!(id, "same");
                    self.sizes.lock().unwrap().push((cols, rows));
                    self.attached.notify_one();
                    Ok(self.next.lock().unwrap().take().unwrap())
                })
            }
        }
        let (frames_tx, frames) = tokio_mpsc::channel(8);
        let (control, mut initial_controls) = tokio_mpsc::channel(8);
        let (_sid, session_id) = tokio::sync::watch::channel(Some("same".to_string()));
        let initial = ExecSession {
            frames,
            control,
            session_id,
        };
        let (next_frames, frames) = tokio_mpsc::channel(8);
        let (control, mut next_controls) = tokio_mpsc::channel(8);
        let (_next_sid, session_id) = tokio::sync::watch::channel(Some("same".to_string()));
        let source = Arc::new(ResizeSource {
            initial: Mutex::new(Some(initial)),
            next: Mutex::new(Some(ExecSession {
                frames,
                control,
                session_id,
            })),
            sizes: Mutex::new(Vec::new()),
            attached: tokio::sync::Notify::new(),
        });
        let (events, _events_rx) = tokio_mpsc::channel(8);
        let (input, controls) = tokio_mpsc::channel(8);
        let spec = thegn_svc::provider::ExecSpec {
            argv: vec!["sh".into()],
            tty: true,
            cols: 80,
            rows: 24,
            env: vec![],
            cwd: None,
        };
        let task = tokio::spawn(relay_exec(
            1,
            source.clone(),
            "test".into(),
            "local".into(),
            ExecOpen::Open(spec),
            events,
            None,
            controls,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        input
            .send(ExecControl::Resize {
                cols: 120,
                rows: 50,
            })
            .await
            .unwrap();
        assert_eq!(
            initial_controls.recv().await,
            Some(ExecControl::Resize {
                cols: 120,
                rows: 50
            })
        );
        drop(frames_tx);
        tokio::time::timeout(Duration::from_secs(2), source.attached.notified())
            .await
            .unwrap();
        assert_eq!(*source.sizes.lock().unwrap(), vec![(120, 50)]);
        assert!(
            next_controls.try_recv().is_err(),
            "already-sent controls must not replay"
        );
        next_frames.send(ExecFrame::Exit(0)).await.unwrap();
        task.await.unwrap();
    }

    /// The first stream dies before taking a resize: the attach sends that size
    /// and the relay must not forward its retained copy as well.
    #[tokio::test]
    async fn a_resize_the_dead_stream_never_took_reaches_the_wire_once() {
        use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
        use thegn_core::control_wire::{EventFrame, Hello, PROTO_VERSION};

        /// Greet one attach and report each resize or input it sends.
        async fn serve(mut ws: WebSocket, wire: tokio_mpsc::UnboundedSender<String>) {
            let hello = EventFrame::Hello(Hello {
                proto: PROTO_VERSION,
                proto_min: PROTO_VERSION,
                proto_max: PROTO_VERSION,
                server: "test".into(),
                scopes: Vec::new(),
                features: Vec::new(),
                limits: Box::default(),
            });
            ws.send(Message::Binary(hello.encode().into()))
                .await
                .unwrap();
            while let Some(Ok(message)) = ws.recv().await {
                match message {
                    Message::Text(text) => wire.send(text.to_string()).unwrap(),
                    Message::Binary(_) => wire.send("input".into()).unwrap(),
                    _ => {}
                }
            }
        }

        /// The daemon source, but the first stream's control side is already
        /// closed when the relay gets it.
        struct DyingFirst {
            daemon: crate::daemon::client::LazyDaemonSource,
            first_frames: Mutex<Option<tokio_mpsc::Receiver<ExecFrame>>>,
        }
        impl crate::pane_source::ExecSource for DyingFirst {
            fn open<'a>(
                &'a self,
                spec: &'a thegn_svc::provider::ExecSpec,
            ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
                Box::pin(async move {
                    let first =
                        crate::pane_source::ExecSource::attach(self, "same", spec.cols, spec.rows)
                            .await?;
                    let (control, _) = tokio_mpsc::channel(1);
                    Ok(ExecSession {
                        frames: self.first_frames.lock().unwrap().take().unwrap(),
                        control,
                        session_id: first.session_id,
                    })
                })
            }
            fn attach<'a>(
                &'a self,
                id: &'a str,
                cols: u16,
                rows: u16,
            ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
                crate::pane_source::ExecSource::attach(&self.daemon, id, cols, rows)
            }
        }

        let (wire_tx, mut wire) = tokio_mpsc::unbounded_channel();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let app = axum::Router::new().route(
            "/v1/sessions/{id}/attach",
            axum::routing::get(move |upgrade: WebSocketUpgrade| {
                let wire = wire_tx.clone();
                async move { upgrade.on_upgrade(move |ws| serve(ws, wire)) }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (_first_frames_tx, first_frames) = tokio_mpsc::channel(1);
        let source = Arc::new(DyingFirst {
            daemon: crate::daemon::client::LazyDaemonSource {
                cfg: thegn_core::config::Config::default().daemon,
                control_addr: None,
                worktree: None,
                pane_request_id: None,
                admission_root: None,
                secret_env_file_path: None,
                secret_env_file: None,
                server_launch: None,
                attached_once: Default::default(),
                gap_streak: Default::default(),
                last_client: Mutex::new(crate::daemon::outage::PinnedDaemon {
                    client: Some(thegn_svc::control::client::ControlClient::new(
                        thegn_svc::control::client::ControlAddr::Tcp {
                            addr,
                            token: "fixture-token".into(),
                        },
                    )),
                    ..Default::default()
                }),
                client_id: crate::daemon::client::pane_client_id(),
            },
            first_frames: Mutex::new(Some(first_frames)),
        });
        let (events, _events_rx) = tokio_mpsc::channel(8);
        let (input, controls) = tokio_mpsc::channel(8);
        let task = tokio::spawn(relay_exec(
            1,
            source,
            "test".into(),
            "local".into(),
            ExecOpen::Open(thegn_svc::provider::ExecSpec {
                argv: vec!["sh".into()],
                tty: true,
                cols: 80,
                rows: 24,
                env: vec![],
                cwd: None,
            }),
            events,
            None,
            controls,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        input
            .send(ExecControl::Resize {
                cols: 120,
                rows: 50,
            })
            .await
            .unwrap();
        // Forwarded after anything the relay retained, so it ends the count.
        input.send(ExecControl::Stdin(b"x".to_vec())).await.unwrap();
        let mut resizes = Vec::new();
        loop {
            let message = tokio::time::timeout(Duration::from_secs(10), wire.recv())
                .await
                .unwrap()
                .unwrap();
            if message == "input" {
                break;
            }
            resizes.push(serde_json::from_str::<serde_json::Value>(&message).unwrap());
        }
        assert_eq!(
            resizes,
            vec![serde_json::json!({ "type": "resize", "rows": 50, "cols": 120 })]
        );
        drop(input);
        task.await.unwrap();
        server.abort();
    }
    use super::*;
    use std::time::Duration;

    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }

    #[test]
    fn program_name_uses_argv0_stem() {
        assert_eq!(program_name(&["/usr/bin/lazygit".into()]), "lazygit");
        assert_eq!(program_name(&["nvim".into(), "file".into()]), "nvim");
        assert_eq!(program_name(&[]), "");
    }

    #[test]
    fn is_interactive_shell_matches_known_shells() {
        for s in ["sh", "bash", "zsh", "dash", "fish"] {
            assert!(is_interactive_shell(s), "{s} should be a shell");
        }
        for s in ["-bash", "-zsh"] {
            assert!(is_interactive_shell(s), "{s} should be a login shell");
        }
        for s in ["cargo", "make", "nvim", "lazygit", ""] {
            assert!(!is_interactive_shell(s), "{s} should not be a shell");
        }
    }

    #[test]
    fn is_routine_pane_covers_shells_and_unnamed_panes() {
        // Shells and unnamed (empty-program) panes are routine: a clean exit is
        // noise, not a "<x> finished" notification.
        for s in ["sh", "bash", "zsh", "dash", "fish", "-bash", "-zsh", ""] {
            assert!(is_routine_pane(s), "{s:?} should be routine");
        }
        // Real, named programs are tasks worth surfacing on a clean exit.
        for s in ["cargo", "make", "nvim", "lazygit", "yazi"] {
            assert!(!is_routine_pane(s), "{s} should not be routine");
        }
    }

    #[test]
    fn program_name_reaches_past_shell_to_inline_command() {
        // The tool-drawer pattern: `sh -c "exec yazi"` → "yazi".
        assert_eq!(program_name(&sh("exec yazi")), "yazi");
        assert_eq!(program_name(&sh("lazygit --version")), "lazygit");
        assert_eq!(
            program_name(&["sh".into(), "-ec".into(), "exec yazi".into()]),
            "yazi"
        );
        assert_eq!(
            program_name(&["bash".into(), "-xc".into(), "exec yazi".into()]),
            "yazi"
        );
        assert_eq!(
            program_name(&[
                "sh".into(),
                "./script.sh".into(),
                "-ec".into(),
                "yazi".into()
            ]),
            "sh"
        );
        assert_eq!(
            program_name(&[
                "sh".into(),
                "-s".into(),
                "--".into(),
                "-ec".into(),
                "yazi".into()
            ]),
            "sh"
        );
        // An inline script names no program: the session is the shell's.
        for script in [
            "i=0; while :; do echo $i; done",
            "while :; do date; sleep 1; done",
            "cd /tmp && ls",
            "FOO=1 make",
            "echo hi | cat",
            "'quoted prog' --flag",
        ] {
            assert_eq!(program_name(&sh(script)), "sh", "{script}");
        }
        // A login shell with no inline command is just the shell.
        assert_eq!(program_name(&["/bin/zsh".into(), "-i".into()]), "zsh");
        // Regression: the `${SHELL:-/bin/sh} -l` login-shell placeholder must
        // not be stemmed into garbage like `sh}` — fall back to the outer
        // shell name instead.
        assert_eq!(
            program_name(&[
                "/bin/zsh".into(),
                "-lc".into(),
                "${SHELL:-/bin/sh} -l".into(),
            ]),
            "zsh"
        );
    }

    #[test]
    fn agent_program_name_stems_or_falls_back() {
        assert_eq!(agent_program_name("claude --continue", "claude"), "claude");
        assert_eq!(
            agent_program_name("/home/u/.thegn/pi/bin/pi --acp", "pi"),
            "pi"
        );
        // Shell metacharacters aren't a path: fall back to the config name.
        assert_eq!(agent_program_name("${AGENT:-claude}", "claude"), "claude");
        assert_eq!(agent_program_name("", "codex"), "codex");
    }

    #[test]
    fn output_input_stamps_track_feed_and_user_input_only() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(8);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        assert_eq!(pane.output_stamps(), (None, None));
        // A host-generated protocol reply stamps neither side — it must not
        // mask the querying app's own output as keystroke echo.
        pane.write_reply(b"\x1b[?6c").unwrap();
        assert_eq!(pane.output_stamps(), (None, None));
        assert_eq!(pane.user_input_stamp(), None);
        // Restore-time scrollback repaint bypasses `feed`: not live output.
        pane.repaint_scrollback("old history");
        assert_eq!(pane.output_stamps(), (None, None));
        // Live output stamps the output side only.
        pane.feed(b"spinner frame");
        let (out, inp) = pane.output_stamps();
        assert!(out.is_some() && inp.is_none());
        // User input stamps the input side.
        pane.write_input(b"y").unwrap();
        assert!(pane.output_stamps().1.is_some());
        assert!(pane.user_input_stamp().is_some());

        // Host writes and resizes are not user activity (a resize still stamps
        // the echo-detection input side, so check it on a fresh pane).
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(8);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.write_host_input(b"host relaunch\r").unwrap();
        assert_eq!(pane.user_input_stamp(), None);
        pane.resize(25, 81).unwrap();
        assert_eq!(pane.user_input_stamp(), None);
    }

    #[test]
    fn corner_role_clears_recording_and_refuses_reenable_after_filtered_fragments() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(8);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        let cfg = thegn_core::config::ReplayConfig::default();
        pane.enable_recording(crate::replay::Recording::from_config(&cfg, 24, 80));
        pane.feed(b"before corner");
        assert!(pane.recording().is_some());

        pane.enter_corner_role();
        assert!(pane.recording().is_none());
        // Fragments left by the kitty relay must never be retained as a
        // standalone stream after removed control boundaries.
        pane.feed(b"\x1b[5");
        pane.feed(b"C\r\n\x1b]0;unfinished");
        pane.enable_recording(crate::replay::Recording::from_config(&cfg, 24, 80));
        pane.feed(b"title\x07");
        assert!(pane.recording().is_none());
    }

    #[test]
    fn ordinary_pane_recording_exports_the_bytes_it_receives() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(8);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        let cfg = thegn_core::config::ReplayConfig::default();
        pane.enable_recording(crate::replay::Recording::from_config(&cfg, 24, 80));
        pane.feed(b"center bytes\r\n");
        let mut cast = Vec::new();
        pane.recording().unwrap().export_cast(&mut cast).unwrap();
        let cast = String::from_utf8(cast).unwrap();
        assert!(cast.contains("center bytes\\r\\n"));
    }

    #[test]
    fn host_query_reply_surfaces_full_and_closed_pane_input() {
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel(1);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.write_reply(b"first").unwrap();
        assert!(matches!(
            pane.write_reply(b"second"),
            Err(StdinSendError::Full)
        ));
        drop(ctrl_rx);
        assert!(matches!(
            pane.write_reply(b"third"),
            Err(StdinSendError::Closed)
        ));
    }

    #[test]
    fn osc_133_captures_only_completed_command_spans() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(4);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.feed(b"cargo test\r\n");
        assert!(!pane.command_capture_available());
        pane.feed(
            b"\x1b]133;A\x07\x1b]133;B\x07cargo test\r\n\x1b]133;C\x07build output cargo test\r\n",
        );
        pane.feed(b"\x1b]133;A\x07\x1b]133;B\x07cargo test\r\n\x1b]133;C\x07");
        assert!(pane.command_capture_available());
        assert_eq!(pane.command_history().len(), 2);
        assert!(
            pane.command_history()
                .iter()
                .all(|record| record.command == "cargo test")
        );
        assert_eq!(pane.command_history()[0].history_position, 1);
    }

    #[test]
    fn osc_133_scanner_handles_fragments_invalid_fields_and_cancellation() {
        let mut parser = Osc133Parser::default();
        assert!(parser.feed(b"\x1b]13").is_empty());
        assert_eq!(parser.feed(b"3;B\x07"), vec![(4, Osc133Mark::PromptEnd)]);
        assert!(parser.feed(b"\x1b]133;D;256\x07").is_empty());
        assert!(parser.feed(b"\x1b]133;B;aid=ok\x18").is_empty());
        assert_eq!(
            parser.feed(b"\x1b]133;D;255;aid=zsh\x07"),
            vec![(20, Osc133Mark::CommandFinished)]
        );
        assert_eq!(
            parser.feed(b"\x1b]133;A;k=s;aid=zsh\x1b\\"),
            vec![(21, Osc133Mark::SecondaryPrompt)]
        );
    }

    #[test]
    fn osc_133_scanner_restarts_after_an_osc_ended_by_a_new_escape() {
        let mut parser = Osc133Parser::default();
        // An OSC cut short by another escape ends there, as in the emulator;
        // the following mark must still be recognized.
        let bytes = b"\x1b]0;unterminated\x1b]133;B\x07";
        assert_eq!(
            parser.feed(bytes),
            vec![(bytes.len(), Osc133Mark::PromptEnd)]
        );
        let bytes = b"\x1b]2;title\x1b[0m\x1b]133;C\x07";
        assert_eq!(
            parser.feed(bytes),
            vec![(bytes.len(), Osc133Mark::CommandStart)]
        );
        let bytes = b"\x1b]2;title\x1b\x1b]133;D\x07";
        assert_eq!(
            parser.feed(bytes),
            vec![(bytes.len(), Osc133Mark::CommandFinished)]
        );
    }

    #[test]
    fn osc_133_capture_backspace_erases_whole_utf8_characters() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(4);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.feed("\x1b]133;B\x07echo é\x08 \x08x\x1b]133;C\x07".as_bytes());
        assert_eq!(pane.command_history()[0].command, "echo x");
        // Erase echoed in a later chunk than the character it erases.
        pane.feed("\x1b]133;B\x07ls ü".as_bytes());
        pane.feed(b"\x08");
        pane.feed(b" \x08a\x1b]133;C\x07");
        assert_eq!(pane.command_history()[1].command, "ls a");
        assert_eq!(decode_edited_command("cd 日\x08x".as_bytes()), "cd x");
        // Backspace never crosses a line break, even over orphaned bytes.
        let mut bytes = b"a\n\xa9".to_vec();
        erase_last_char(&mut bytes);
        assert_eq!(bytes, b"a\n");
        erase_last_char(&mut bytes);
        assert_eq!(bytes, b"a\n");
    }

    #[test]
    fn osc_133_captures_multiline_commands_and_prunes_evicted_positions() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(4);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.history = HistoryBuffer::new(2);
        pane.feed(b"before\n");
        pane.feed(b"\x1b]133;B\x07cargo test \\\n--lib\r\n\x1b]133;C\x07");
        assert_eq!(pane.command_history()[0].command, "cargo test \\\n--lib");
        pane.feed(b"one\ntwo\nthree\n");
        assert!(pane.command_history().is_empty());
    }

    #[test]
    fn osc_133_capture_uses_edited_input_and_skips_zsh_secondary_prompt() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(4);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.feed(b"\x1b]133;B\x07echo a\x08b\x1b]133;C\x07");
        assert_eq!(pane.command_history()[0].command, "echo b");

        pane.feed(b"\x1b]133;B\x07echo one\n");
        pane.feed(b"\x1b]133;A;k=s\x07% ");
        pane.feed(b"\x1b]133;B\x07echo two\r\n\x1b]133;C\x07");
        assert_eq!(pane.command_history()[1].command, "echo one\necho two");
    }

    #[test]
    fn osc_133_cancelled_input_and_new_prompt_discard_open_capture() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(4);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.feed(b"\x1b]133;B\x07cancel this\x1b]133;D\x07ordinary\x1b]133;C\x07");
        assert!(pane.command_history().is_empty());
        pane.feed(b"\x1b]133;B\x07fresh command\x1b]133;C\x07");
        assert_eq!(pane.command_history().len(), 1);
        assert_eq!(pane.command_history()[0].command, "fresh command");
    }

    #[test]
    fn osc_133_requires_input_boundary_and_recovers_from_bad_or_cancelled_marks() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(4);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.feed(b"\x1b]133;A\x07\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;D;bad\x07");
        assert!(!pane.command_capture_available());
        assert!(pane.command_history().is_empty());

        pane.feed(b"\x1b]133;B;bad=field\x07\x1b]133;B;0\x01\x07\x1b]133;B\x18");
        assert!(!pane.command_capture_available());
        pane.feed(b"\x1b]133;");
        pane.feed(b"B\x07valid input\x1b]133;C\x07");
        assert!(pane.command_capture_available());
        assert_eq!(pane.command_history()[0].command, "valid input");
    }

    #[test]
    fn osc_133_uses_rewritten_row_position_and_prunes_on_next_append() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(4);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.history = HistoryBuffer::new(1);
        pane.feed(b"old row\n");
        pane.feed(b"\x1b[1A\x1b[2K\x1b]133;B\x07rewritten command\r\n\x1b]133;C\x07");
        assert_eq!(pane.command_history()[0].history_position, 0);
        pane.feed(b"next append\n");
        assert!(pane.command_history().is_empty());
    }

    #[test]
    fn osc_133_capture_marks_command_truncated_at_byte_limit() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(4);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.history = HistoryBuffer::new(8);
        pane.feed(b"\x1b]133;B\x07");
        pane.feed(&vec![b'x'; MAX_CAPTURED_COMMAND_BYTES + 128]);
        pane.feed(b"\x1b]133;C\x07");
        assert_eq!(
            pane.command_history()[0].command.len(),
            MAX_CAPTURED_COMMAND_BYTES
        );
        assert!(pane.command_history()[0].truncated);
        assert!(!pane.history.is_empty());
        assert!(pane.command_history()[0].history_position >= pane.history.oldest_line_position());
    }

    #[test]
    fn osc_133_state_does_not_cross_stream_generation_boundary() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(4);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.feed(b"\x1b]133;B\x07old input\x1b]133;");
        pane.reset_command_capture(true);
        // Chunks still queued from the old generation update history but do not
        // feed the reset scanner or capture state.
        pane.feed_generation(b"B\x07\x1b]133;C\x07", false);
        assert!(!pane.command_capture_available());
        assert!(pane.command_history().is_empty());
        pane.feed(b"\x1b]133;B\x07fresh input\x1b]133;C\x07");
        assert!(pane.command_capture_available());
        assert_eq!(pane.command_history().len(), 1);
        assert_eq!(pane.command_history()[0].command, "fresh input");
    }

    #[test]
    fn rerun_requires_an_untouched_prompt_and_fresh_fallback_clears_history() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(4);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.feed(b"\x1b]133;B\x07");
        assert!(pane.command_prompt_ready());
        pane.write_input(b"draft").unwrap();
        assert!(!pane.command_prompt_ready());
        // Host-typed input (an agent relaunch) also touches the prompt.
        pane.feed(b"\x1b]133;B\x07");
        assert!(pane.command_prompt_ready());
        pane.write_host_input(b"relaunch\r").unwrap();
        assert!(!pane.command_prompt_ready());

        // PS2: `B` after a secondary prompt leaves readiness false.
        pane.feed(b"\x1b]133;A\x07\x1b]133;B\x07cd /tmp &&\x1b]133;A;k=s\x07\x1b]133;B\x07");
        assert!(!pane.command_prompt_ready());
        pane.feed(b"\x1b]133;A\x07\x1b]133;B\x07");
        assert!(pane.command_prompt_ready());
        // Orphan continuation byte after a complete multibyte char.
        let mut bytes = "echo é".as_bytes().to_vec();
        bytes.push(0x80);
        erase_last_char(&mut bytes);
        assert_eq!(bytes, "echo é".as_bytes());
        assert_eq!(decode_edited_command(b"echo \xc3\xa9\x80\x08x"), "echo éx");
        pane.feed(b"\x1b]133;C\x07");

        pane.feed(b"\x1b]133;B\x07old command\x1b]133;C\x07");
        assert!(!pane.command_prompt_ready());
        assert_eq!(pane.command_history().len(), 1);
        pane.reset_command_capture(true);
        assert!(!pane.command_capture_available());
        assert!(!pane.command_prompt_ready());
        assert!(pane.command_history().is_empty());
    }

    #[test]
    fn fresh_session_discards_queued_stdin_but_keeps_latest_resize() {
        let (controls_tx, mut controls_rx) = tokio_mpsc::channel(4);
        controls_tx
            .try_send(ExecControl::Stdin(b"old rerun".to_vec()))
            .unwrap();
        controls_tx
            .try_send(ExecControl::Resize { cols: 90, rows: 30 })
            .unwrap();
        controls_tx
            .try_send(ExecControl::Stdin(b"old enter".to_vec()))
            .unwrap();
        let mut pending = Some(ExecControl::Stdin(b"pending rerun".to_vec()));
        let mut size = (80, 24);

        assert!(discard_recovery_stdin(
            &mut pending,
            &mut controls_rx,
            &mut size
        ));
        assert_eq!(size, (90, 30));
        assert_eq!(pending, Some(ExecControl::Resize { cols: 90, rows: 30 }));
        assert!(controls_rx.try_recv().is_err());
    }

    #[test]
    fn stream_large_input_is_sent_as_ordered_chunks() {
        let (ctrl_tx, mut ctrl_rx) = tokio_mpsc::channel(4);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        let input = vec![b'x'; 100 * 1024];

        pane.write_input(&input).unwrap();

        let mut received = Vec::new();
        for _ in 0..4 {
            match ctrl_rx.try_recv().unwrap() {
                ExecControl::Stdin(chunk) => received.extend(chunk),
                other => panic!("expected stdin chunk, got {other:?}"),
            }
        }
        assert_eq!(received, input);
        assert!(ctrl_rx.try_recv().is_err());
    }

    #[test]
    fn stream_large_input_checks_capacity_before_sending() {
        let (ctrl_tx, mut ctrl_rx) = tokio_mpsc::channel(2);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        let input = vec![b'x'; 100 * 1024];

        assert!(matches!(
            pane.write_input(&input),
            Err(StdinSendError::Full)
        ));
        assert!(ctrl_rx.try_recv().is_err());
    }

    #[test]
    fn stream_resize_while_full_is_delivered_on_next_write() {
        let (ctrl_tx, mut ctrl_rx) = tokio_mpsc::channel(2);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);

        pane.write_input(b"a").unwrap();
        pane.write_input(b"b").unwrap();
        pane.resize(30, 90).unwrap();
        assert_eq!(ctrl_rx.try_recv(), Ok(ExecControl::Stdin(b"a".to_vec())));
        assert_eq!(ctrl_rx.try_recv(), Ok(ExecControl::Stdin(b"b".to_vec())));

        pane.write_input(b"after").unwrap();
        assert_eq!(
            ctrl_rx.try_recv(),
            Ok(ExecControl::Resize { cols: 90, rows: 30 })
        );
        assert_eq!(
            ctrl_rx.try_recv(),
            Ok(ExecControl::Stdin(b"after".to_vec()))
        );
    }

    #[test]
    fn stream_newer_resize_replaces_pending_size() {
        let (ctrl_tx, mut ctrl_rx) = tokio_mpsc::channel(2);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);

        pane.write_input(b"a").unwrap();
        pane.write_input(b"b").unwrap();
        pane.resize(30, 90).unwrap();
        pane.resize(40, 100).unwrap();
        assert_eq!(ctrl_rx.try_recv(), Ok(ExecControl::Stdin(b"a".to_vec())));
        assert_eq!(ctrl_rx.try_recv(), Ok(ExecControl::Stdin(b"b".to_vec())));

        pane.write_input(b"after").unwrap();
        assert_eq!(
            ctrl_rx.try_recv(),
            Ok(ExecControl::Resize {
                cols: 100,
                rows: 40
            })
        );
        assert_eq!(
            ctrl_rx.try_recv(),
            Ok(ExecControl::Stdin(b"after".to_vec()))
        );
    }

    #[test]
    fn pty_round_trip_lands_output_in_grid() {
        if !cfg!(unix) {
            return;
        }
        let (tx, mut rx) = tokio_mpsc::channel(1024);
        let mut pane =
            PtyPane::spawn_with_env(0, &sh("printf 'hello-pty'"), None, &[], 24, 80, tx, None)
                .unwrap();
        assert!(
            drain_until_exit(&mut pane, &mut rx, 5000),
            "child should exit"
        );
        assert_eq!(
            pane.emulator()
                .row_text(0)
                .map(|r| r.trim_end().to_string()),
            Some("hello-pty".to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_pty_releases_private_secret_after_exit_and_pre_exec_failure() {
        use std::os::unix::fs::PermissionsExt;

        let state = crate::testenv::IsolatedState::new();
        let secret_dir = state.state_home().join("thegn/run/sandbox-env");
        std::fs::create_dir_all(&secret_dir).unwrap();
        std::fs::set_permissions(&secret_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let dropped_path = secret_dir.join("pane-dropped-plan.env");
        std::fs::write(&dropped_path, "API_KEY=dropped-plan-sentinel\n").unwrap();
        std::fs::set_permissions(&dropped_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let dropped_owner =
            thegn_core::sandbox::SecretEnvFile::adopt_private_path(dropped_path.clone())
                .expect("private state file is adoptable");
        let plan = crate::agent::LaunchSpec {
            argv: vec!["/bin/sh".into()],
            cwd: None,
            env: Vec::new(),
            secret_env_file: Some(dropped_owner),
            backend: "host".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: false,
            provider_sandbox: false,
        };
        drop(plan);
        wait_secret_file_removed(&dropped_path);

        let path = secret_dir.join("pane-sentinel.env");
        std::fs::write(&path, "API_KEY=local-pane-sentinel\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let owner = thegn_core::sandbox::SecretEnvFile::adopt_private_path(path.clone())
            .expect("private state file is adoptable");

        let argv = sh(&format!("cat '{}'", path.display()));
        assert!(!argv.iter().any(|arg| arg.contains("local-pane-sentinel")));
        let (tx, mut rx) = tokio_mpsc::channel(128);
        let mut pane =
            PtyPane::spawn_with_env_and_secret(31, &argv, None, &[], 24, 80, tx, None, Some(owner))
                .unwrap();
        assert!(drain_until_exit(&mut pane, &mut rx, 5000));
        assert!(
            pane.emulator()
                .row_text(0)
                .is_some_and(|row| row.contains("local-pane-sentinel")),
            "the child reads the secret env file"
        );
        wait_secret_file_removed(&path);

        std::fs::write(&path, "API_KEY=pre-exec-sentinel\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let owner = thegn_core::sandbox::SecretEnvFile::adopt_private_path(path.clone())
            .expect("private state file is adoptable");
        let (tx, _rx) = tokio_mpsc::channel(1);
        let error = match PtyPane::spawn_with_env_and_secret(
            32,
            &["/no/such/thegn-test-program".into()],
            None,
            &[],
            24,
            80,
            tx,
            None,
            Some(owner),
        ) {
            Ok(_) => panic!("missing executable unexpectedly spawned"),
            Err(error) => error,
        };
        assert!(!error.to_string().contains("pre-exec-sentinel"));
        wait_secret_file_removed(&path);
    }

    #[cfg(unix)]
    fn wait_secret_file_removed(path: &std::path::Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!path.exists(), "secret env file cleanup did not complete");
    }

    #[test]
    fn pty_write_input_delivers_through_writer_thread() {
        if !cfg!(unix) {
            return;
        }
        // End-to-end delivery through the real wiring: loop-side write_input →
        // StdinTx → writer thread → child stdin. `read x` blocks the child on
        // stdin, so the echoed reply proves the queued bytes actually reached
        // the PTY (no unit-level fake can prove this).
        let (tx, mut rx) = tokio_mpsc::channel(1024);
        let mut pane = PtyPane::spawn_with_env(
            0,
            &sh("read x; echo \"got-$x\""),
            None,
            &[],
            24,
            80,
            tx,
            None,
        )
        .unwrap();
        pane.write_input(b"hi\n").unwrap();
        assert!(
            drain_until_exit(&mut pane, &mut rx, 10_000),
            "child should exit after reading stdin"
        );
        let grid: Vec<String> = (0..4)
            .filter_map(|r| pane.emulator().row_text(r))
            .map(|r| r.trim_end().to_string())
            .collect();
        assert!(
            grid.iter().any(|l| l.contains("got-hi")),
            "stdin round-trip output must land in the grid: {grid:?}"
        );
    }

    #[test]
    fn large_write_does_not_block() {
        if !cfg!(unix) {
            return;
        }
        // Regression for the deferred large-paste hang: a ~1MB write into a
        // child that never reads stdin must queue-and-return immediately, not
        // park the caller (the old write_all blocked once the kernel's ~64KB
        // PTY buffer filled). 500ms is generous; the block used to be 2s+.
        let (tx, _rx) = tokio_mpsc::channel(1024);
        let mut pane =
            PtyPane::spawn_with_env(0, &sh("sleep 2"), None, &[], 24, 80, tx, None).unwrap();
        let big = vec![b'x'; 1024 * 1024];
        let start = std::time::Instant::now();
        let res = pane.write_input_owned(big);
        assert!(res.is_ok(), "one large chunk fits the queue: {res:?}");
        assert!(
            start.elapsed() < std::time::Duration::from_millis(500),
            "write_input must not block the caller: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn spawn_with_env_firewalls_launcher_creds_but_keeps_infra() {
        if !cfg!(unix) {
            return;
        }
        // The clear-then-allowlist firewall: a credential-shaped var present in
        // thegn's OWN environment must NOT reach a spawned pane, while curated
        // infrastructure (PATH) still does. Mutate GH_TOKEN under the shared
        // ENV_LOCK (via EnvGuard) so it serializes with — and can't be seen by —
        // other env-reading tests in this binary; the guard restores the prior
        // value on drop.
        let _env = crate::testenv::EnvVarGuard::set(&[("GH_TOKEN", "leak-me-if-you-can")]);
        let env = [("THEGN_SANDBOX_ENABLED".to_string(), "false".to_string())];
        let (tx, mut rx) = tokio_mpsc::channel(1024);
        let mut pane = PtyPane::spawn_with_env(
            0,
            &sh(
                r#"printf 'PATH=%s TOK=[%s] SB=[%s]' "${PATH:+set}" "$GH_TOKEN" \
                    "$THEGN_SANDBOX_ENABLED""#,
            ),
            None,
            &env,
            24,
            80,
            tx,
            None,
        )
        .unwrap();
        assert!(
            drain_until_exit(&mut pane, &mut rx, 5000),
            "child should exit"
        );
        // `_env` (EnvGuard) restores the prior GH_TOKEN on drop — no manual unset.
        let line = pane
            .emulator()
            .row_text(0)
            .map(|r| r.trim_end().to_string())
            .unwrap_or_default();
        assert!(
            line.contains("PATH=set"),
            "base infra env (PATH) must reach the pane: {line:?}"
        );
        assert!(
            line.contains("TOK=[]"),
            "launcher-shell GH_TOKEN must be firewalled out of the pane: {line:?}"
        );
        assert!(
            line.contains("SB=[]"),
            "sandbox controls must not be forwarded into pane processes: {line:?}"
        );
    }

    #[test]
    fn history_tail_captures_recent_output_and_repaint_repaints_it() {
        if !cfg!(unix) {
            return;
        }
        // A pane that prints three lines: the history ring should hold them, and
        // history_tail returns the bounded, blank-trimmed tail.
        let (tx, mut rx) = tokio_mpsc::channel(1024);
        let mut pane = PtyPane::spawn_with_env(
            0,
            &sh(r"printf 'l1\nl2\nl3\n'"),
            None,
            &[],
            24,
            80,
            tx,
            None,
        )
        .unwrap();
        assert!(drain_until_exit(&mut pane, &mut rx, 5000), "child exits");
        let tail = pane.history_tail(10);
        assert!(
            tail.contains("l2") && tail.contains("l3"),
            "tail keeps recent history: {tail:?}"
        );
        // A cap of 1 keeps at most the single last non-blank line; 0 disables.
        assert!(pane.history_tail(1).lines().count() <= 1);
        assert_eq!(pane.history_tail(0), "");

        // repaint_scrollback feeds captured text straight into a fresh pane's
        // emulator so the restored history lands in the grid before new output.
        let (tx2, _rx2) = tokio_mpsc::channel(1024);
        let mut fresh =
            PtyPane::spawn_with_env(0, &sh("sleep 0.2"), None, &[], 24, 80, tx2, None).unwrap();
        fresh.repaint_scrollback("restored-a\nrestored-b");
        let seen = |needle: &str| {
            (0..24).any(|r| {
                fresh
                    .emulator()
                    .row_text(r)
                    .unwrap_or_default()
                    .contains(needle)
            })
        };
        assert!(seen("restored-a"), "first repainted line lands in the grid");
        assert!(
            seen("restored-b"),
            "second repainted line lands in the grid"
        );
        // Empty text is a no-op (no panic, nothing painted over row 0).
        fresh.repaint_scrollback("");
    }

    #[test]
    fn resize_propagates_to_child_via_winsize() {
        if !cfg!(unix) {
            return;
        }
        // `stty size` prints "rows cols" read from the PTY winsize.
        let (tx, mut rx) = tokio_mpsc::channel(1024);
        let mut pane =
            PtyPane::spawn_with_env(0, &sh("stty size"), None, &[], 30, 100, tx, None).unwrap();
        assert!(drain_until_exit(&mut pane, &mut rx, 5000));
        assert_eq!(
            pane.emulator()
                .row_text(0)
                .map(|r| r.trim_end().to_string()),
            Some("30 100".to_string())
        );
    }

    #[test]
    fn same_size_resize_is_a_noop() {
        // A resize to the current geometry must not touch the child — no winsize
        // change is sent. This guards the Wayland/niri refocus path, where a
        // same-size window re-configure would otherwise SIGWINCH every pane and
        // make full-screen TUIs clear+redraw (a visible black flash).
        let (ctrl_tx, mut ctrl_rx) = tokio_mpsc::channel::<ExecControl>(16);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);

        // Same size → nothing emitted on the control channel.
        pane.resize(24, 80).unwrap();
        assert!(
            ctrl_rx.try_recv().is_err(),
            "same-size resize must not signal the child"
        );

        // A genuine size change → a Resize control frame is emitted.
        pane.resize(30, 90).unwrap();
        match ctrl_rx.try_recv() {
            Ok(ExecControl::Resize { cols, rows }) => assert_eq!((cols, rows), (90, 30)),
            other => panic!("expected a Resize control frame, got {other:?}"),
        }
    }

    /// A real resize marks the pane's output as solicited, so the SIGWINCH
    /// repaint every full-screen TUI answers with cannot read as unsolicited
    /// agent work (which made one sidebar toggle mark every agent-bearing
    /// worktree busy). A same-size no-op resize must NOT stamp — it never
    /// signalled the child, so there is no repaint to suppress.
    #[test]
    fn real_resize_marks_output_solicited_but_a_noop_resize_does_not() {
        let (ctrl_tx, _rx) = tokio_mpsc::channel::<ExecControl>(16);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        assert_eq!(pane.output_stamps(), (None, None));

        // Same geometry: no SIGWINCH, so no solicited-output stamp either.
        pane.resize(24, 80).unwrap();
        assert_eq!(
            pane.output_stamps().1,
            None,
            "a no-op resize must not mask real agent output as a repaint"
        );

        // A genuine change stamps, putting the repaint burst inside the
        // echo-suppression window `agent_output::unsolicited_age` applies.
        pane.resize(30, 90).unwrap();
        assert!(
            pane.output_stamps().1.is_some(),
            "a real resize must mark the ensuing repaint solicited"
        );
    }

    #[test]
    fn stream_pane_relays_frames_input_resize_and_session_id() {
        use std::time::Duration;
        use thegn_svc::provider::{ExecControl, ExecFrame, ExecSession};

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        // server→loop, provider→relay (frames), pane→relay (control),
        // relay→provider (control), session-id announce.
        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let (frames_tx, frames_rx) = tokio_mpsc::channel::<ExecFrame>(64);
        let (pane_ctrl_tx, pane_ctrl_rx) = tokio_mpsc::channel::<ExecControl>(64);
        let (prov_ctrl_tx, mut prov_ctrl_rx) = tokio_mpsc::channel::<ExecControl>(64);
        let (sid_tx, sid_rx) = tokio::sync::watch::channel::<Option<String>>(None);
        let cell = Arc::new(Mutex::new(None));
        let session = ExecSession {
            frames: frames_rx,
            control: prov_ctrl_tx,
            session_id: sid_rx,
        };
        let cell_task = cell.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<SessionEnd>();
        rt.spawn(async move {
            let mut pane_ctrl_rx = pane_ctrl_rx;
            let end = relay_session(
                7,
                session,
                &tx,
                None,
                &mut pane_ctrl_rx,
                &cell_task,
                std::time::Duration::ZERO,
            )
            .await;
            let _ = done_tx.send(end); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        });

        // 1. provider stdout → PaneEvent::Output, and it lands in the grid.
        frames_tx
            .blocking_send(ExecFrame::Stdout(b"hello-stream".to_vec()))
            .unwrap();
        let mut pane = PtyPane::test_stream(pane_ctrl_tx, 24, 80);
        match rx.blocking_recv() {
            Some(PaneEvent::Output(7, b)) => {
                assert_eq!(b, b"hello-stream");
                pane.feed(&b);
            }
            other => panic!("expected Output, got {other:?}"),
        }
        assert_eq!(
            pane.emulator()
                .row_text(0)
                .map(|r| r.trim_end().to_string()),
            Some("hello-stream".to_string())
        );

        // 2. pane input + resize are forwarded to the provider side.
        pane.write_input(b"abc").unwrap();
        assert_eq!(
            prov_ctrl_rx.blocking_recv(),
            Some(ExecControl::Stdin(b"abc".to_vec()))
        );
        pane.resize(30, 100).unwrap();
        assert_eq!(
            prov_ctrl_rx.blocking_recv(),
            Some(ExecControl::Resize {
                cols: 100,
                rows: 30
            })
        );

        // 3. the announced session id is published for reattach.
        sid_tx.send(Some("sess-9".into())).unwrap();
        let mut got = None;
        for _ in 0..200 {
            if let Some(s) = cell.lock().unwrap().clone() {
                got = Some(s);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(got.as_deref(), Some("sess-9"));

        // 4. a provider exit ends the session as Exited(code) (relay_exec is what
        // turns that into PaneEvent::Exit).
        frames_tx.blocking_send(ExecFrame::Exit(0)).unwrap();
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(2)),
            Ok(SessionEnd::Exited(0))
        );
    }

    /// A hand-built `crate::pane_source::ExecSource` for relay tests:
    /// `attach` always fails (a reaped/expired session), `open` hands out the
    /// stashed session once, and `kill_session` records what it was asked to
    /// kill.
    struct TestSource {
        session: Mutex<Option<ExecSession>>,
        kills: Arc<Mutex<Vec<String>>>,
        opens: Arc<std::sync::atomic::AtomicU32>,
    }

    impl crate::pane_source::ExecSource for TestSource {
        fn open<'a>(
            &'a self,
            _spec: &'a thegn_svc::provider::ExecSpec,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                self.session
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("open exhausted"))
            })
        }
        fn attach<'a>(
            &'a self,
            _session: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async move { Err(anyhow::anyhow!("session gone (reaped)")) })
        }
        fn session_absent<'a>(
            &'a self,
            _session: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<bool>> {
            Box::pin(async { Ok(true) })
        }
        fn kill_session<'a>(
            &'a self,
            session: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                self.kills.lock().unwrap().push(session.to_string());
                Ok(())
            })
        }
    }

    struct ReplayAttachSource(Mutex<Option<ExecSession>>);

    impl crate::pane_source::ExecSource for ReplayAttachSource {
        fn open<'a>(
            &'a self,
            _: &'a thegn_svc::provider::ExecSpec,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async { Err(anyhow::anyhow!("live attach must not open")) })
        }

        fn attach<'a>(
            &'a self,
            session: &'a str,
            _: u16,
            _: u16,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async move {
                assert_eq!(session, "live-sid");
                self.0
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("attach exhausted"))
            })
        }
    }

    #[tokio::test]
    async fn live_attach_replays_without_resolving_fallback() {
        let (frames_tx, frames) = tokio_mpsc::channel(8);
        frames_tx
            .send(ExecFrame::Stdout(b"replay".to_vec()))
            .await
            .unwrap();
        let (control, _downstream) = tokio_mpsc::channel(8);
        let (_sid_tx, session_id) = tokio::sync::watch::channel(Some("live-sid".into()));
        let source = Arc::new(ReplayAttachSource(Mutex::new(Some(ExecSession {
            frames,
            control,
            session_id,
        }))));
        let resolver_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let resolver_count = resolver_calls.clone();
        let (events, mut event_rx) = tokio_mpsc::channel(8);
        let (controls, control_rx) = tokio_mpsc::channel(8);
        let relay = tokio::spawn(relay_exec_owned(
            4,
            source,
            "daemon".into(),
            "local".into(),
            ExecOpen::Attach {
                session: "live-sid".into(),
                cols: 80,
                rows: 24,
                fallback: ExecFallback::Deferred(Box::new(move || {
                    resolver_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async {
                        Ok(thegn_svc::provider::ExecSpec {
                            argv: vec!["/bin/sh".into()],
                            tty: true,
                            cols: 80,
                            rows: 24,
                            env: vec![],
                            cwd: None,
                        })
                    })
                })),
            },
            events,
            None,
            control_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            Arc::new(ReachCell::new(SessionReach::Live)),
            None,
            None,
        ));

        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(1), event_rx.recv())
                .await
                .unwrap(),
            Some(PaneEvent::Output(4, bytes)) if bytes == b"replay"
        ));
        assert_eq!(resolver_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(controls);
        tokio::time::timeout(std::time::Duration::from_secs(1), relay)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn blocked_control_owner_close_kills_once_and_detach_preserves_session() {
        for detached in [false, true] {
            let (_frames_tx, frames) = tokio_mpsc::channel(1);
            let (control, _downstream_rx) = tokio_mpsc::channel(1);
            control
                .try_send(ExecControl::Stdin(b"already committed".to_vec()))
                .unwrap();
            let (_sid_tx, session_id) = tokio::sync::watch::channel(Some("owned".to_string()));
            let kills = Arc::new(Mutex::new(Vec::new()));
            let source = Arc::new(TestSource {
                session: Mutex::new(Some(ExecSession {
                    frames,
                    control,
                    session_id,
                })),
                kills: kills.clone(),
                opens: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            });
            let (input, controls) = tokio_mpsc::channel(1);
            input
                .try_send(ExecControl::Stdin(b"pending".to_vec()))
                .unwrap();
            let (lifetime, owner_gone) = tokio::sync::oneshot::channel();
            let (events, _events_rx) = tokio_mpsc::channel(8);
            let task = tokio::spawn(relay_exec_owned(
                1,
                source,
                "test".into(),
                "local".into(),
                ExecOpen::Open(thegn_svc::provider::ExecSpec {
                    argv: vec!["sh".into()],
                    tty: true,
                    cols: 80,
                    rows: 24,
                    env: vec![],
                    cwd: None,
                }),
                events,
                None,
                controls,
                Arc::new(Mutex::new(None)),
                Arc::new(std::sync::atomic::AtomicBool::new(detached)),
                Arc::new(std::sync::atomic::AtomicU32::new(0)),
                Arc::new(ReachCell::new(SessionReach::Live)),
                None,
                Some(owner_gone),
            ));
            // Capacity becomes free only after the relay takes our input. The
            // downstream remains full, so that control is now held pending.
            tokio::time::timeout(Duration::from_secs(1), async {
                while input.capacity() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            // Match PtyPane field teardown: control sender first, lifetime
            // signal next. Frames/watch and downstream receiver remain open.
            drop(input);
            drop(lifetime);
            tokio::time::timeout(Duration::from_millis(200), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                *kills.lock().unwrap(),
                if detached {
                    vec![]
                } else {
                    vec!["owned".to_string()]
                }
            );
        }
    }

    /// Drive `relay_exec` with a dead persisted session: the initial attach
    /// fails, the relay falls back to a FRESH open (no error husk), announces
    /// it with `SessionFallback`, seeds `session_cell` from the watch's
    /// initial value, and — because the pane was dropped without a detach
    /// mark — kills the fresh session server-side on `PaneGone`.
    #[test]
    fn dead_reattach_falls_back_fresh_then_close_kills() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (frames_tx, frames_rx) = tokio_mpsc::channel::<ExecFrame>(8);
        let (prov_ctrl_tx, _prov_ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
        // The daemon adapter's shape: the sid is announced at construction.
        let (_sid_tx, sid_rx) = tokio::sync::watch::channel(Some("fresh-sid".to_string()));
        let kills = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let source = Arc::new(TestSource {
            session: Mutex::new(Some(ExecSession {
                frames: frames_rx,
                control: prov_ctrl_tx,
                session_id: sid_rx,
            })),
            kills: kills.clone(),
            opens: opens.clone(),
        });

        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
        let cell = Arc::new(Mutex::new(None));
        let detach = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pid_cell = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let resolver_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let resolver_count = resolver_calls.clone();
        let spec = thegn_svc::provider::ExecSpec {
            argv: vec!["/bin/sh".into()],
            tty: true,
            cols: 80,
            rows: 24,
            env: vec![],
            cwd: None,
        };
        rt.spawn(relay_exec(
            9,
            source,
            "daemon".into(),
            "local".into(),
            ExecOpen::Attach {
                session: "dead-sid".into(),
                cols: 80,
                rows: 24,
                fallback: ExecFallback::Deferred(Box::new(move || {
                    resolver_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async move { Ok(spec) })
                })),
            },
            tx,
            None,
            ctrl_rx,
            cell.clone(),
            detach,
            pid_cell,
        ));

        // 1. The degraded reattach is announced (no husk, no Exit).
        match rx.blocking_recv() {
            Some(PaneEvent::SessionFallback(9)) => {}
            other => panic!("expected SessionFallback, got {other:?}"),
        }
        // 2. The fresh session's output relays normally.
        frames_tx
            .blocking_send(ExecFrame::Stdout(b"fresh".to_vec()))
            .unwrap();
        match rx.blocking_recv() {
            Some(PaneEvent::Output(9, b)) => assert_eq!(b, b"fresh"),
            other => panic!("expected Output, got {other:?}"),
        }
        // 3. The construction-announced sid was seeded into the cell (a
        //    watch's initial value never fires `changed()`).
        assert_eq!(
            cell.lock().unwrap().as_deref(),
            Some("fresh-sid"),
            "sid must seed from the watch's initial value"
        );
        assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(resolver_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        // 4. Dropping the pane WITHOUT a detach mark = explicit close: the
        //    relay kills the server-side session.
        drop(ctrl_tx);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while kills.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            kills.lock().unwrap().as_slice(),
            ["fresh-sid".to_string()],
            "close must kill the session, not leak a lease"
        );
    }

    struct TransientAttachSource {
        opens: Arc<std::sync::atomic::AtomicU32>,
    }

    impl crate::pane_source::ExecSource for TransientAttachSource {
        fn open<'a>(
            &'a self,
            _spec: &'a thegn_svc::provider::ExecSpec,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            self.opens
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async { Err(anyhow::anyhow!("must not open")) })
        }

        fn attach<'a>(
            &'a self,
            _session: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async { Err(anyhow::anyhow!("transport unavailable")) })
        }
    }

    #[test]
    fn transient_reattach_failure_does_not_open_a_duplicate_shell() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let opens = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let resolver_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let resolver_count = resolver_calls.clone();
        let source = Arc::new(TransientAttachSource {
            opens: opens.clone(),
        });
        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(8);
        let (_ctrl_tx, ctrl_rx) = tokio_mpsc::channel::<ExecControl>(1);
        rt.block_on(relay_exec(
            9,
            source,
            "daemon".into(),
            "local".into(),
            ExecOpen::Attach {
                session: "still-live".into(),
                cols: 80,
                rows: 24,
                fallback: ExecFallback::Deferred(Box::new(move || {
                    resolver_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async {
                        Ok(thegn_svc::provider::ExecSpec {
                            argv: vec!["/bin/sh".into()],
                            tty: true,
                            cols: 80,
                            rows: 24,
                            env: vec![],
                            cwd: None,
                        })
                    })
                })),
            },
            tx,
            None,
            ctrl_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        assert_eq!(opens.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(resolver_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(matches!(rx.blocking_recv(), Some(PaneEvent::Output(9, _))));
        assert!(matches!(rx.blocking_recv(), Some(PaneEvent::Exit(9, None))));
    }

    /// A selected remote peer: every attach fails until `back_at`, except the
    /// first one when `live_first` is set (that session then drops).
    struct OutageSource {
        back_at: tokio::time::Instant,
        live_first: std::sync::atomic::AtomicBool,
        sessions: Mutex<std::collections::VecDeque<ExecSession>>,
    }

    impl crate::pane_source::ExecSource for OutageSource {
        fn open<'a>(
            &'a self,
            _spec: &'a thegn_svc::provider::ExecSpec,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async { panic!("an outage must never open a second shell") })
        }
        fn attach<'a>(
            &'a self,
            session: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async move {
                assert_eq!(session, "agent-sid");
                let live = self
                    .live_first
                    .swap(false, std::sync::atomic::Ordering::SeqCst);
                if !live && tokio::time::Instant::now() < self.back_at {
                    return Err(anyhow::anyhow!("selected control peer is unreachable"));
                }
                self.sessions
                    .lock()
                    .unwrap()
                    .pop_front()
                    .ok_or_else(|| anyhow::anyhow!("no session left"))
            })
        }
        fn outlives_outage(&self) -> bool {
            true
        }
    }

    /// Run a remote pane through a ten-minute outage; returns every event up to
    /// and including the output of the session that answers afterwards.
    async fn events_across_outage(live_first: bool) -> Vec<PaneEvent> {
        let start = tokio::time::Instant::now();
        let outage = std::time::Duration::from_secs(600);
        let mut sessions = std::collections::VecDeque::new();
        if live_first {
            let (first, frames, _control) = scripted_session("agent-sid");
            drop(frames);
            sessions.push_back(first);
        }
        let (back, frames, _control) = scripted_session("agent-sid");
        frames
            .send(ExecFrame::Stdout(b"back".to_vec()))
            .await
            .unwrap();
        sessions.push_back(back);
        let source = Arc::new(OutageSource {
            back_at: start + outage,
            live_first: std::sync::atomic::AtomicBool::new(live_first),
            sessions: Mutex::new(sessions),
        });
        let cell = Arc::new(Mutex::new(None));
        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let (controls, ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
        let relay = tokio::spawn(relay_exec(
            9,
            source,
            "daemon".into(),
            "remote".into(),
            ExecOpen::Attach {
                session: "agent-sid".into(),
                cols: 80,
                rows: 24,
                fallback: ExecFallback::Prepared(sh_spec()),
            },
            tx,
            None,
            ctrl_rx,
            cell.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        let mut events = Vec::new();
        loop {
            let event = tokio::time::timeout(outage * 2, rx.recv())
                .await
                .expect("the pane reattaches once the peer answers")
                .expect("the relay outlives the outage");
            let done = matches!(&event, PaneEvent::Output(9, bytes) if bytes == b"back");
            events.push(event);
            if done {
                break;
            }
        }
        assert!(start.elapsed() >= outage);
        assert_eq!(cell.lock().unwrap().as_deref(), Some("agent-sid"));
        drop(controls);
        relay.await.unwrap();
        events
    }

    #[tokio::test(start_paused = true)]
    async fn remote_pane_reattaches_the_same_session_after_a_ten_minute_outage() {
        let events = events_across_outage(true).await;
        assert!(
            matches!(
                events.as_slice(),
                [PaneEvent::Reattached(9), PaneEvent::Output(9, _)]
            ),
            "no Exit and no fresh shell: {events:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn remote_pane_restored_during_an_outage_says_so_and_then_attaches() {
        let events = events_across_outage(false).await;
        let [PaneEvent::Output(9, notice), PaneEvent::Output(9, _)] = events.as_slice() else {
            panic!("expected one notice, then the live session: {events:?}");
        };
        assert!(String::from_utf8_lossy(notice).contains("remote host unreachable"));
    }

    /// A selected remote peer that now speaks another control protocol.
    struct MismatchedPeerSource;

    impl crate::pane_source::ExecSource for MismatchedPeerSource {
        fn open<'a>(
            &'a self,
            _spec: &'a thegn_svc::provider::ExecSpec,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async { panic!("a protocol mismatch must never open a second shell") })
        }
        fn attach<'a>(
            &'a self,
            _session: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async {
                Err(anyhow::Error::new(
                    thegn_svc::control::client::BootstrapError::VersionSkew {
                        server: "test daemon".into(),
                        daemon_proto: 2,
                        client_proto: 1,
                    },
                ))
            })
        }
        fn outlives_outage(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn remote_protocol_mismatch_on_attach_exits_without_a_code() {
        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(8);
        let (_controls, ctrl_rx) = tokio_mpsc::channel::<ExecControl>(1);
        relay_exec(
            9,
            Arc::new(MismatchedPeerSource),
            "daemon".into(),
            "remote".into(),
            ExecOpen::Attach {
                session: "agent-sid".into(),
                cols: 80,
                rows: 24,
                fallback: ExecFallback::Prepared(sh_spec()),
            },
            tx,
            None,
            ctrl_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        )
        .await;

        let Some(PaneEvent::Output(9, error)) = rx.recv().await else {
            panic!("the mismatch is shown in the pane");
        };
        assert!(String::from_utf8_lossy(&error).contains("control protocol v2"));
        // No exit code: the session may still run, so its leaf must be kept.
        assert!(matches!(rx.recv().await, Some(PaneEvent::Exit(9, None))));
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn fallback_resolver_failure_does_not_open() {
        let (_frames_tx, frames) = tokio_mpsc::channel(1);
        let (control, _downstream) = tokio_mpsc::channel(1);
        let (_sid_tx, session_id) = tokio::sync::watch::channel(Some("replacement".into()));
        let opens = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let source = Arc::new(TestSource {
            session: Mutex::new(Some(ExecSession {
                frames,
                control,
                session_id,
            })),
            kills: Arc::new(Mutex::new(Vec::new())),
            opens: opens.clone(),
        });
        let resolver_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let resolver_count = resolver_calls.clone();
        let (events, mut event_rx) = tokio_mpsc::channel(8);
        let (_controls, control_rx) = tokio_mpsc::channel(1);
        relay_exec(
            5,
            source,
            "daemon".into(),
            "local".into(),
            ExecOpen::Attach {
                session: "dead-sid".into(),
                cols: 80,
                rows: 24,
                fallback: ExecFallback::Deferred(Box::new(move || {
                    resolver_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async { Err(anyhow::anyhow!("launch resolution failed")) })
                })),
            },
            events,
            None,
            control_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        )
        .await;

        assert_eq!(resolver_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(matches!(
            event_rx.recv().await,
            Some(PaneEvent::Output(5, _))
        ));
        assert!(matches!(
            event_rx.recv().await,
            Some(PaneEvent::Exit(5, Some(1)))
        ));
    }

    #[tokio::test]
    async fn cancellation_during_fallback_resolution_discards_result() {
        let (_frames_tx, frames) = tokio_mpsc::channel(1);
        let (control, _downstream) = tokio_mpsc::channel(1);
        let (_sid_tx, session_id) = tokio::sync::watch::channel(Some("replacement".into()));
        let opens = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let source = Arc::new(TestSource {
            session: Mutex::new(Some(ExecSession {
                frames,
                control,
                session_id,
            })),
            kills: Arc::new(Mutex::new(Vec::new())),
            opens: opens.clone(),
        });
        let resolver_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let resolver_count = resolver_calls.clone();
        let resolver_started = Arc::new(tokio::sync::Notify::new());
        let started = resolver_started.clone();
        let (events, _event_rx) = tokio_mpsc::channel(8);
        let (controls, control_rx) = tokio_mpsc::channel(1);
        let relay = tokio::spawn(relay_exec_owned(
            6,
            source,
            "daemon".into(),
            "local".into(),
            ExecOpen::Attach {
                session: "dead-sid".into(),
                cols: 80,
                rows: 24,
                fallback: ExecFallback::Deferred(Box::new(move || {
                    resolver_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    started.notify_one();
                    Box::pin(std::future::pending::<
                        anyhow::Result<thegn_svc::provider::ExecSpec>,
                    >())
                })),
            },
            events,
            None,
            control_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            Arc::new(ReachCell::new(SessionReach::Live)),
            None,
            None,
        ));
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            resolver_started.notified(),
        )
        .await
        .unwrap();
        drop(controls);
        tokio::time::timeout(std::time::Duration::from_secs(1), relay)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolver_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn owner_close_immediately_before_fallback_resolution_completes_discards_result() {
        let (_frames_tx, frames) = tokio_mpsc::channel(1);
        let (control, _downstream) = tokio_mpsc::channel(1);
        let (_sid_tx, session_id) = tokio::sync::watch::channel(Some("replacement".into()));
        let opens = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let source = Arc::new(TestSource {
            session: Mutex::new(Some(ExecSession {
                frames,
                control,
                session_id,
            })),
            kills: Arc::new(Mutex::new(Vec::new())),
            opens: opens.clone(),
        });
        let resolver_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let resolver_count = resolver_calls.clone();
        let (events, _event_rx) = tokio_mpsc::channel(8);
        let (controls, control_rx) = tokio_mpsc::channel(1);
        relay_exec(
            7,
            source,
            "daemon".into(),
            "local".into(),
            ExecOpen::Attach {
                session: "dead-sid".into(),
                cols: 80,
                rows: 24,
                fallback: ExecFallback::Deferred(Box::new(move || {
                    resolver_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async move {
                        drop(controls);
                        Ok(thegn_svc::provider::ExecSpec {
                            argv: vec!["/bin/sh".into()],
                            tty: true,
                            cols: 80,
                            rows: 24,
                            env: vec![],
                            cwd: None,
                        })
                    })
                })),
            },
            events,
            None,
            control_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        )
        .await;

        assert_eq!(resolver_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    struct DeferredReconnectSource {
        attached: Mutex<Option<ExecSession>>,
        replacement: Mutex<Option<ExecSession>>,
        opened_specs: Mutex<Vec<thegn_svc::provider::ExecSpec>>,
    }

    impl crate::pane_source::ExecSource for DeferredReconnectSource {
        fn open<'a>(
            &'a self,
            spec: &'a thegn_svc::provider::ExecSpec,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async move {
                self.opened_specs.lock().unwrap().push(spec.clone());
                self.replacement
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("replacement exhausted"))
            })
        }

        fn attach<'a>(
            &'a self,
            session: &'a str,
            _: u16,
            _: u16,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async move {
                assert_eq!(session, "deferred-reconnect-sid");
                self.attached
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("session gone (reaped)"))
            })
        }

        fn session_absent<'a>(
            &'a self,
            _: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<bool>> {
            Box::pin(async { Ok(true) })
        }
    }

    #[tokio::test]
    async fn deferred_reconnect_replays_then_opens_once_with_resolved_configuration() {
        let (replay_tx, replay_frames) = tokio_mpsc::channel(8);
        replay_tx
            .send(ExecFrame::Stdout(b"replayed".to_vec()))
            .await
            .unwrap();
        let (replay_control, mut replay_control_rx) = tokio_mpsc::channel(8);
        let (_replay_sid_tx, replay_sid) =
            tokio::sync::watch::channel(Some("deferred-reconnect-sid".into()));
        let (replacement_frames_tx, replacement_frames) = tokio_mpsc::channel(8);
        let (replacement_control, _replacement_control_rx) = tokio_mpsc::channel(8);
        let (_replacement_sid_tx, replacement_sid) =
            tokio::sync::watch::channel(Some("replacement-sid".into()));
        let source = Arc::new(DeferredReconnectSource {
            attached: Mutex::new(Some(ExecSession {
                frames: replay_frames,
                control: replay_control,
                session_id: replay_sid,
            })),
            replacement: Mutex::new(Some(ExecSession {
                frames: replacement_frames,
                control: replacement_control,
                session_id: replacement_sid,
            })),
            opened_specs: Mutex::new(Vec::new()),
        });
        let resolver_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let resolver_count = resolver_calls.clone();
        let (events, mut event_rx) = tokio_mpsc::channel(16);
        let (controls, control_rx) = tokio_mpsc::channel(8);
        let resolved = thegn_svc::provider::ExecSpec {
            argv: vec!["/bin/custom-shell".into(), "--login".into()],
            tty: true,
            cols: 80,
            rows: 24,
            env: vec![("TASK_MODE".into(), "review".into())],
            cwd: Some("/workspace/project".into()),
        };
        let resolver_spec = resolved.clone();
        let relay = tokio::spawn(relay_exec_owned(
            8,
            source.clone(),
            "daemon".into(),
            "local".into(),
            ExecOpen::Attach {
                session: "deferred-reconnect-sid".into(),
                cols: 80,
                rows: 24,
                fallback: ExecFallback::Deferred(Box::new(move || {
                    resolver_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async move { Ok(resolver_spec) })
                })),
            },
            events,
            None,
            control_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            Arc::new(ReachCell::new(SessionReach::Live)),
            None,
            None,
        ));

        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(1), event_rx.recv())
                .await
                .unwrap(),
            Some(PaneEvent::Output(8, bytes)) if bytes == b"replayed"
        ));
        controls
            .send(ExecControl::Resize {
                cols: 101,
                rows: 37,
            })
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), replay_control_rx.recv(),)
                .await
                .unwrap(),
            Some(ExecControl::Resize {
                cols: 101,
                rows: 37
            })
        );
        drop(replay_tx);
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(3), event_rx.recv())
                .await
                .unwrap(),
            Some(PaneEvent::SessionFallback(8))
        ));
        {
            let opened = source.opened_specs.lock().unwrap();
            assert_eq!(opened.len(), 1);
            assert_eq!(opened[0].argv, resolved.argv);
            assert_eq!(opened[0].tty, resolved.tty);
            assert_eq!(opened[0].env, resolved.env);
            assert_eq!(opened[0].cwd, resolved.cwd);
            assert_eq!((opened[0].cols, opened[0].rows), (101, 37));
        }
        assert_eq!(resolver_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(controls);
        tokio::time::timeout(std::time::Duration::from_secs(1), relay)
            .await
            .unwrap()
            .unwrap();
        drop(replacement_frames_tx);
    }

    /// The reconnect ladder's silent reopen is a DEGRADE, not a resume: the
    /// re-opened session is a NEW shell that may print nothing forever, so the
    /// relay must announce it with `SessionFallback` — the same notification
    /// the initial attach-degrade sends — or the loop never watchdogs the
    /// blank pane (THE-84).
    #[test]
    fn ladder_reopen_after_drop_emits_session_fallback() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (frames_tx, frames_rx) = tokio_mpsc::channel::<ExecFrame>(8);
        let (prov_ctrl_tx, _prov_ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
        // The daemon adapter's shape: the sid is announced at construction.
        let (_sid_tx, sid_rx) = tokio::sync::watch::channel(Some("fresh-sid".to_string()));
        let kills = Arc::new(Mutex::new(Vec::new()));
        let source = Arc::new(TestSource {
            session: Mutex::new(Some(ExecSession {
                frames: frames_rx,
                control: prov_ctrl_tx,
                session_id: sid_rx,
            })),
            kills: kills.clone(),
            opens: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        });

        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
        let cell = Arc::new(Mutex::new(None));
        let detach = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pid_cell = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let spec = thegn_svc::provider::ExecSpec {
            argv: vec!["/bin/sh".into()],
            tty: true,
            cols: 80,
            rows: 24,
            env: vec![],
            cwd: None,
        };
        rt.spawn(relay_exec(
            9,
            source.clone(),
            "daemon".into(),
            "local".into(),
            ExecOpen::Open(spec),
            tx,
            None,
            ctrl_rx,
            cell.clone(),
            detach,
            pid_cell,
        ));

        // Prove the relay opened the first session (it consumed the source's
        // only one): output from frames_tx must arrive as an Output event.
        frames_tx
            .blocking_send(ExecFrame::Stdout(b"pre".to_vec()))
            .unwrap();
        match rx.blocking_recv() {
            Some(PaneEvent::Output(9, b)) => assert_eq!(b, b"pre"),
            other => panic!("expected Output from the first session, got {other:?}"),
        }
        // NOW park a SECOND session for the ladder's reopen (before the drop,
        // so the reopen finds it).
        let (frames_tx2, frames_rx2) = tokio_mpsc::channel::<ExecFrame>(8);
        let (prov_ctrl_tx2, _prov_ctrl_rx2) = tokio_mpsc::channel::<ExecControl>(8);
        let (_sid_tx2, sid_rx2) = tokio::sync::watch::channel(Some("fresh-sid-2".to_string()));
        source.session.lock().unwrap().replace(ExecSession {
            frames: frames_rx2,
            control: prov_ctrl_tx2,
            session_id: sid_rx2,
        });

        // The session drops (socket closed, no exit); the reattach fails (the
        // source's attach always errs) and the ladder re-opens a FRESH session.
        drop(frames_tx);
        match rx.blocking_recv() {
            Some(PaneEvent::SessionFallback(9)) => {}
            other => panic!("expected SessionFallback after the ladder reopen, got {other:?}"),
        }
        // The reopened session relays normally.
        frames_tx2
            .blocking_send(ExecFrame::Stdout(b"reopened".to_vec()))
            .unwrap();
        match rx.blocking_recv() {
            Some(PaneEvent::Output(9, b)) => assert_eq!(b, b"reopened"),
            other => panic!("expected Output from the reopened session, got {other:?}"),
        }
        // Dropping the pane closes the REOPENED session server-side.
        drop(ctrl_tx);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while kills.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            kills.lock().unwrap().as_slice(),
            ["fresh-sid-2".to_string()],
            "close must kill the reopened session"
        );
    }

    struct OpenFailureSource {
        daemon_unreachable: bool,
    }

    impl crate::pane_source::ExecSource for OpenFailureSource {
        fn open<'a>(
            &'a self,
            _spec: &'a thegn_svc::provider::ExecSpec,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async move {
                let error = anyhow::anyhow!("boom");
                if self.daemon_unreachable {
                    Err(error.context(crate::daemon::client::DaemonUnreachable))
                } else {
                    Err(error)
                }
            })
        }

        fn attach<'a>(
            &'a self,
            _session: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async { Err(anyhow::anyhow!("boom")) })
        }

        fn session_absent<'a>(
            &'a self,
            _session: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<bool>> {
            Box::pin(async { Ok(true) })
        }
    }

    #[tokio::test]
    async fn relay_open_failure_without_marker_still_exits() {
        let source = Arc::new(OpenFailureSource {
            daemon_unreachable: false,
        });
        let (events, mut rx) = tokio_mpsc::channel(8);
        let (_controls, ctrl_rx) = tokio_mpsc::channel(8);
        relay_exec(
            9,
            source,
            "test".into(),
            "local".into(),
            ExecOpen::Open(sh_spec()),
            events,
            None,
            ctrl_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        )
        .await;
        assert!(matches!(rx.recv().await, Some(PaneEvent::Output(9, _))));
        assert!(matches!(rx.recv().await, Some(PaneEvent::Exit(9, Some(1)))));
    }

    #[tokio::test]
    async fn relay_open_failure_with_marker_emits_daemon_open_failed() {
        let source = Arc::new(OpenFailureSource {
            daemon_unreachable: true,
        });
        let (events, mut rx) = tokio_mpsc::channel(8);
        let (_controls, ctrl_rx) = tokio_mpsc::channel(8);
        relay_exec(
            9,
            source,
            "test".into(),
            "local".into(),
            ExecOpen::Open(sh_spec()),
            events,
            None,
            ctrl_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        )
        .await;
        assert!(matches!(
            rx.recv().await,
            Some(PaneEvent::DaemonOpenFailed(9, reason))
                if reason.contains("pane daemon unreachable")
        ));
        assert!(rx.try_recv().is_err(), "no Exit follows the typed event");
    }

    /// A daemon-backed pane whose daemon died: reattach fails, the old session
    /// is absent, and `opens` holds the outcome of each open, last one first.
    /// An open past its end reports the daemon unreachable.
    struct DeadDaemonSource {
        opens: Mutex<Vec<Result<ExecSession>>>,
        outage: Mutex<Option<Arc<crate::pane_recovery::DaemonOutage>>>,
    }

    impl crate::pane_source::ExecSource for DeadDaemonSource {
        fn open<'a>(
            &'a self,
            _spec: &'a thegn_svc::provider::ExecSpec,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            let next = self.opens.lock().unwrap().pop();
            Box::pin(async move {
                next.unwrap_or_else(|| {
                    Err(anyhow::anyhow!("did not come up")
                        .context(crate::daemon::client::DaemonUnreachable))
                })
            })
        }

        fn attach<'a>(
            &'a self,
            _session: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async { Err(anyhow::anyhow!("connection refused")) })
        }

        fn session_absent<'a>(
            &'a self,
            _session: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<bool>> {
            Box::pin(async { Ok(true) })
        }

        fn take_daemon_outage(&self) -> Option<Arc<crate::pane_recovery::DaemonOutage>> {
            self.outage.lock().unwrap().take()
        }
    }

    async fn relay_events_after_daemon_death(
        reopen: Option<Result<ExecSession>>,
    ) -> Vec<PaneEvent> {
        // Its frame sender is already gone, so the first session drops at once.
        let (first, _, _first_control) = scripted_session("old-sid");
        let outage = crate::pane_recovery::DaemonOutage::default();
        outage.settle(1, None);
        let source = Arc::new(DeadDaemonSource {
            opens: Mutex::new(reopen.into_iter().chain([Ok(first)]).collect()),
            outage: Mutex::new(Some(Arc::new(outage))),
        });
        let (events, mut rx) = tokio_mpsc::channel(8);
        let (_controls, ctrl_rx) = tokio_mpsc::channel(8);
        let relay = tokio::spawn(relay_exec(
            9,
            source,
            "daemon".into(),
            "local".into(),
            ExecOpen::Open(sh_spec()),
            events,
            None,
            ctrl_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        let mut seen = Vec::new();
        while seen.len() < 2 {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("relay reports the dead daemon")
                .expect("relay keeps its channel until it reported");
            seen.push(event);
        }
        relay.abort();
        seen
    }

    #[tokio::test]
    async fn dead_daemon_reopen_reports_the_outage_then_the_fallback() {
        let (replacement, _frames, _control) = scripted_session("new-sid");
        let events = relay_events_after_daemon_death(Some(Ok(replacement))).await;
        assert!(matches!(&events[0], PaneEvent::DaemonOutage(9, outage)
            if outage.message() == "pane daemon stopped unexpectedly; 1 session lost"));
        assert!(matches!(events[1], PaneEvent::SessionFallback(9)));
    }

    /// The replacement daemon came up but refused the session: the pane ends,
    /// and the outage is still named before it does.
    #[tokio::test]
    async fn dead_daemon_reopen_that_is_rejected_still_reports_the_outage() {
        let rejected = Err(anyhow::anyhow!("session limit reached"));
        let events = relay_events_after_daemon_death(Some(rejected)).await;
        assert!(matches!(&events[0], PaneEvent::DaemonOutage(9, _)));
        assert!(matches!(events[1], PaneEvent::Exit(9, None)));
    }

    /// While a pane waits for the shared restart, a worktree delete must find
    /// nothing to signal: the session child is dead and its pid can be reused.
    #[test]
    fn a_withdrawn_pid_leaves_nothing_for_a_worktree_delete_to_signal() {
        let (control, _control_rx) = tokio_mpsc::channel::<ExecControl>(8);
        let pane = PtyPane::test_daemon_stream(control, "old-sid".into(), 24, 80);
        let cell = pane.pid_cell.clone().expect("a stream pane caches a pid");
        cell.store(4242, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            pane.delete_stop(),
            Some(crate::worktree_lifecycle::PaneStop::Group(4242))
        ));

        // What the daemon source does through `share_pid_cell` before waiting.
        cell.store(0, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(pane.live_pid(), None);
        assert!(pane.delete_stop().is_none());
    }

    /// `Exit(None)` here would remove a split pane's leaf and say "Pane
    /// crashed"; the typed failure keeps the leaf and names the daemon.
    #[tokio::test]
    async fn dead_daemon_that_cannot_restart_asks_for_an_in_process_pane() {
        let events = relay_events_after_daemon_death(None).await;
        assert!(matches!(events[0], PaneEvent::DaemonOutage(9, _)));
        assert!(matches!(&events[1], PaneEvent::DaemonOpenFailed(9, reason)
            if reason.contains("pane daemon unreachable") && reason.contains("did not come up")));
    }

    #[tokio::test]
    async fn selected_peer_health_failure_emits_output_and_exit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        let source = Arc::new(crate::daemon::client::LazyDaemonSource {
            cfg: thegn_core::config::Config::default().daemon,
            control_addr: Some(thegn_svc::control::client::ControlAddr::Tcp {
                addr,
                token: "fixture-token".into(),
            }),
            worktree: None,
            pane_request_id: None,
            admission_root: None,
            secret_env_file_path: None,
            secret_env_file: None,
            server_launch: None,
            attached_once: Default::default(),
            gap_streak: Default::default(),
            last_client: Default::default(),
            client_id: crate::daemon::client::pane_client_id(),
        });
        let (events, mut rx) = tokio_mpsc::channel(8);
        let (_controls, ctrl_rx) = tokio_mpsc::channel(8);
        relay_exec(
            9,
            source,
            "test".into(),
            "local".into(),
            ExecOpen::Open(sh_spec()),
            events,
            None,
            ctrl_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        )
        .await;
        assert!(matches!(rx.recv().await, Some(PaneEvent::Output(9, _))));
        assert!(matches!(rx.recv().await, Some(PaneEvent::Exit(9, Some(1)))));
    }

    #[tokio::test]
    async fn attach_fallback_open_never_emits_daemon_open_failed() {
        let source = Arc::new(OpenFailureSource {
            daemon_unreachable: true,
        });
        let (events, mut rx) = tokio_mpsc::channel(8);
        let (_controls, ctrl_rx) = tokio_mpsc::channel(8);
        relay_exec(
            9,
            source,
            "test".into(),
            "local".into(),
            ExecOpen::Attach {
                session: "gone".into(),
                cols: 80,
                rows: 24,
                fallback: ExecFallback::Prepared(sh_spec()),
            },
            events,
            None,
            ctrl_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        )
        .await;
        assert!(matches!(rx.recv().await, Some(PaneEvent::Output(9, _))));
        assert!(matches!(rx.recv().await, Some(PaneEvent::Exit(9, Some(1)))));
        assert!(rx.try_recv().is_err());
    }

    /// Relay source with scripted `open` outcomes (in order), an always-absent
    /// `attach`, per-session pids, and recorded health reports.
    struct ScriptedSource {
        opens: Mutex<std::collections::VecDeque<Option<ExecSession>>>,
        pids: Vec<(&'static str, u32)>,
        health: Arc<Mutex<Vec<bool>>>,
        retry_open_failures: bool,
        open_calls: Arc<std::sync::atomic::AtomicUsize>,
        launched_on_ambiguous_failure: Arc<std::sync::atomic::AtomicUsize>,
        ambiguous_failure: bool,
    }

    impl crate::pane_source::ExecSource for ScriptedSource {
        fn open<'a>(
            &'a self,
            _spec: &'a thegn_svc::provider::ExecSpec,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async move {
                self.open_calls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let result = self.opens.lock().unwrap().pop_front().flatten();
                match result {
                    Some(session) => Ok(session),
                    None => {
                        if self.ambiguous_failure {
                            self.launched_on_ambiguous_failure
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        Err(anyhow::anyhow!("sandbox not back yet"))
                    }
                }
            })
        }
        fn attach<'a>(
            &'a self,
            _session: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async { Err(anyhow::anyhow!("session gone")) })
        }
        fn session_absent<'a>(
            &'a self,
            _session: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<bool>> {
            Box::pin(async { Ok(true) })
        }
        fn report_health(&self, ok: bool) {
            self.health.lock().unwrap().push(ok);
        }
        fn retry_open_after_error(&self, _error: &anyhow::Error) -> bool {
            self.retry_open_failures
        }
        fn session_pid<'a>(
            &'a self,
            session: &'a str,
        ) -> futures::future::BoxFuture<'a, Option<u32>> {
            let pid = self
                .pids
                .iter()
                .find(|(s, _)| *s == session)
                .map(|(_, p)| *p);
            Box::pin(async move { pid })
        }
    }

    fn scripted_session(
        sid: &str,
    ) -> (
        ExecSession,
        tokio_mpsc::Sender<ExecFrame>,
        tokio_mpsc::Receiver<ExecControl>,
    ) {
        let (frames_tx, frames) = tokio_mpsc::channel::<ExecFrame>(8);
        let (control, control_rx) = tokio_mpsc::channel::<ExecControl>(8);
        let (_sid_tx, session_id) = tokio::sync::watch::channel(Some(sid.to_string()));
        (
            ExecSession {
                frames,
                control,
                session_id,
            },
            frames_tx,
            control_rx,
        )
    }

    fn recv_event(
        rt: &tokio::runtime::Runtime,
        rx: &mut tokio_mpsc::Receiver<PaneEvent>,
    ) -> Option<PaneEvent> {
        rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
                .await
                .expect("timed out waiting for pane event")
        })
    }

    fn sh_spec() -> thegn_svc::provider::ExecSpec {
        thegn_svc::provider::ExecSpec {
            argv: vec!["/bin/sh".into()],
            tty: true,
            cols: 80,
            rows: 24,
            env: vec![],
            cwd: None,
        }
    }

    struct PausedReopenSource {
        first: Mutex<Option<ExecSession>>,
        replacement: Mutex<Option<ExecSession>>,
        open_calls: std::sync::atomic::AtomicUsize,
        replacement_started: tokio::sync::Notify,
        allow_replacement: tokio::sync::Notify,
    }

    impl crate::pane_source::ExecSource for PausedReopenSource {
        fn open<'a>(
            &'a self,
            _spec: &'a thegn_svc::provider::ExecSpec,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async move {
                if self
                    .open_calls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    == 0
                {
                    self.first
                        .lock()
                        .unwrap()
                        .take()
                        .ok_or_else(|| anyhow::anyhow!("missing first session"))
                } else {
                    self.replacement_started.notify_one();
                    self.allow_replacement.notified().await;
                    self.replacement
                        .lock()
                        .unwrap()
                        .take()
                        .ok_or_else(|| anyhow::anyhow!("missing replacement session"))
                }
            })
        }

        fn attach<'a>(
            &'a self,
            _session: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async { Err(anyhow::anyhow!("session gone")) })
        }

        fn session_absent<'a>(
            &'a self,
            _session: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<bool>> {
            Box::pin(async { Ok(true) })
        }

        fn session_pid<'a>(
            &'a self,
            session: &'a str,
        ) -> futures::future::BoxFuture<'a, Option<u32>> {
            Box::pin(async move { (session == "first-sid").then_some(4242) })
        }
    }

    /// A reopen onto a FRESH session whose pid is unknown must clear the old
    /// session's pid: that child is dead, and `delete_stop` would otherwise
    /// signal whatever process group later reuses its pid.
    #[test]
    fn ladder_reopen_does_not_keep_the_dead_sessions_pid() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (first, frames_tx, _c1) = scripted_session("first-sid");
        let (second, frames_tx2, _c2) = scripted_session("second-sid");
        let source = Arc::new(PausedReopenSource {
            first: Mutex::new(Some(first)),
            replacement: Mutex::new(Some(second)),
            open_calls: std::sync::atomic::AtomicUsize::new(0),
            replacement_started: tokio::sync::Notify::new(),
            allow_replacement: tokio::sync::Notify::new(),
        });
        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let (_ctrl_tx, ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
        let pid_cell = Arc::new(std::sync::atomic::AtomicU32::new(0));
        rt.spawn(relay_exec(
            9,
            source.clone(),
            "daemon".into(),
            "local".into(),
            ExecOpen::Open(sh_spec()),
            tx,
            None,
            ctrl_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pid_cell.clone(),
        ));
        frames_tx
            .blocking_send(ExecFrame::Stdout(b"pre".to_vec()))
            .unwrap();
        assert!(matches!(
            recv_event(&rt, &mut rx),
            Some(PaneEvent::Output(9, _))
        ));
        assert_eq!(pid_cell.load(std::sync::atomic::Ordering::Relaxed), 4242);

        drop(frames_tx);
        rt.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                source.replacement_started.notified(),
            )
            .await
            .expect("replacement open did not start");
        });
        assert_eq!(
            pid_cell.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "authoritative absence must clear the old pid before awaiting replacement"
        );
        source.allow_replacement.notify_one();
        assert!(matches!(
            recv_event(&rt, &mut rx),
            Some(PaneEvent::SessionFallback(9))
        ));
        // Output from the reopened session confirms the paused open completed.
        frames_tx2
            .blocking_send(ExecFrame::Stdout(b"fresh".to_vec()))
            .unwrap();
        assert!(matches!(
            recv_event(&rt, &mut rx),
            Some(PaneEvent::Output(9, _))
        ));
        assert_eq!(
            pid_cell.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the dead session's pid must not describe the fresh session"
        );
    }

    /// Scripted session I/O with the real daemon source's pid lookup.
    struct DaemonPidSource {
        session: Mutex<Option<ExecSession>>,
        daemon: crate::daemon::client::LazyDaemonSource,
    }

    impl crate::pane_source::ExecSource for DaemonPidSource {
        fn open<'a>(
            &'a self,
            _spec: &'a thegn_svc::provider::ExecSpec,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async move {
                self.session
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("missing session"))
            })
        }

        fn attach<'a>(
            &'a self,
            _session: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async { Err(anyhow::anyhow!("session gone")) })
        }

        fn session_pid<'a>(
            &'a self,
            session: &'a str,
        ) -> futures::future::BoxFuture<'a, Option<u32>> {
            crate::pane_source::ExecSource::session_pid(&self.daemon, session)
        }
    }

    /// THE-4600: a pane on a network daemon must not turn the peer's pid into a
    /// local process-group stop when its worktree is deleted.
    #[tokio::test]
    async fn network_daemon_pane_has_no_local_pid_or_delete_stop() {
        use thegn_svc::control::client::{ControlAddr, ControlClient};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = ControlAddr::Tcp {
            addr: listener.local_addr().unwrap().to_string(),
            token: "fixture-token".into(),
        };
        let app = axum::Router::new().route(
            "/v1/sessions",
            axum::routing::get(|| async {
                let row = thegn_svc::control::SessionInfo {
                    id: "remote-sid".into(),
                    pid: Some(4242),
                    ..Default::default()
                };
                axum::Json(serde_json::json!({ "sessions": [row] }))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (session, frames_tx, _controls) = scripted_session("remote-sid");
        let source = Arc::new(DaemonPidSource {
            session: Mutex::new(Some(session)),
            daemon: crate::daemon::client::LazyDaemonSource {
                cfg: thegn_core::config::Config::default().daemon,
                control_addr: Some(addr.clone()),
                worktree: None,
                pane_request_id: None,
                admission_root: None,
                secret_env_file_path: None,
                secret_env_file: None,
                server_launch: None,
                attached_once: Default::default(),
                gap_streak: Default::default(),
                last_client: Mutex::new(crate::daemon::outage::PinnedDaemon {
                    client: Some(ControlClient::new(addr)),
                    ..Default::default()
                }),
                client_id: crate::daemon::client::pane_client_id(),
            },
        });
        let (tx, mut rx) = tokio_mpsc::channel(8);
        let pane = PtyPane::spawn_stream(
            9,
            source,
            "daemon".into(),
            "local".into(),
            ExecOpen::Open(sh_spec()),
            "sh".into(),
            24,
            80,
            tx,
            None,
            &tokio::runtime::Handle::current(),
            None,
        );
        // The relay settles the pid before it forwards any output.
        frames_tx
            .send(ExecFrame::Stdout(b"ready".to_vec()))
            .await
            .unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for pane output");
        assert!(matches!(event, Some(PaneEvent::Output(9, _))));

        assert!(pane.is_daemon_backed());
        assert_eq!(pane.live_pid(), None);
        assert!(pane.delete_stop().is_none());
        server.abort();
    }

    /// A source-proven pre-launch failure must not end the pane while the
    /// reconnect budget remains: the ladder retries and reports unhealthy.
    #[test]
    fn ladder_retries_a_failed_reopen_within_the_budget() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (first, frames_tx, _c1) = scripted_session("first-sid");
        let (second, frames_tx2, _c2) = scripted_session("second-sid");
        let health = Arc::new(Mutex::new(Vec::new()));
        let source = Arc::new(ScriptedSource {
            opens: Mutex::new([Some(first), None, Some(second)].into()),
            pids: vec![],
            health: health.clone(),
            retry_open_failures: true,
            open_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            launched_on_ambiguous_failure: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            ambiguous_failure: false,
        });
        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let (_ctrl_tx, ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
        rt.spawn(relay_exec(
            9,
            source,
            "daemon".into(),
            "local".into(),
            ExecOpen::Open(sh_spec()),
            tx,
            None,
            ctrl_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        frames_tx
            .blocking_send(ExecFrame::Stdout(b"pre".to_vec()))
            .unwrap();
        assert!(matches!(
            recv_event(&rt, &mut rx),
            Some(PaneEvent::Output(9, _))
        ));

        drop(frames_tx);
        match recv_event(&rt, &mut rx) {
            Some(PaneEvent::SessionFallback(9)) => {}
            other => panic!("expected a retried reopen, got {other:?}"),
        }
        frames_tx2
            .blocking_send(ExecFrame::Stdout(b"fresh".to_vec()))
            .unwrap();
        assert!(matches!(
            recv_event(&rt, &mut rx),
            Some(PaneEvent::Output(9, _))
        ));
        assert_eq!(*health.lock().unwrap(), vec![true, false, true]);
    }

    /// An open error after a launch has an unknown outcome. The relay must not
    /// open again and leave the first replacement shell without a pane owner.
    #[test]
    fn ladder_does_not_retry_an_ambiguous_failed_open() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (first, frames_tx, _c1) = scripted_session("first-sid");
        let open_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let launched = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let source = Arc::new(ScriptedSource {
            opens: Mutex::new([Some(first), None, None].into()),
            pids: vec![],
            health: Arc::new(Mutex::new(Vec::new())),
            retry_open_failures: false,
            open_calls: open_calls.clone(),
            launched_on_ambiguous_failure: launched.clone(),
            ambiguous_failure: true,
        });
        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let (_ctrl_tx, ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
        rt.spawn(relay_exec(
            9,
            source,
            "daemon".into(),
            "local".into(),
            ExecOpen::Open(sh_spec()),
            tx,
            None,
            ctrl_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        frames_tx
            .blocking_send(ExecFrame::Stdout(b"pre".to_vec()))
            .unwrap();
        assert!(matches!(
            recv_event(&rt, &mut rx),
            Some(PaneEvent::Output(9, _))
        ));
        drop(frames_tx);
        assert!(matches!(
            recv_event(&rt, &mut rx),
            Some(PaneEvent::Exit(9, None))
        ));
        assert_eq!(open_calls.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(launched.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    /// The quit path marks panes detached — dropping one must NOT kill its
    /// session (it keeps running for the next launch to reattach).
    #[test]
    fn detached_pane_drop_does_not_kill_session() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (frames_tx, frames_rx) = tokio_mpsc::channel::<ExecFrame>(8);
        let (prov_ctrl_tx, _prov_ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
        let (_sid_tx, sid_rx) = tokio::sync::watch::channel(Some("kept-sid".to_string()));
        let kills = Arc::new(Mutex::new(Vec::new()));
        let source = Arc::new(TestSource {
            session: Mutex::new(Some(ExecSession {
                frames: frames_rx,
                control: prov_ctrl_tx,
                session_id: sid_rx,
            })),
            kills: kills.clone(),
            opens: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        });
        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
        let detach = Arc::new(std::sync::atomic::AtomicBool::new(true)); // quit marked it
        let spec = thegn_svc::provider::ExecSpec {
            argv: vec!["/bin/sh".into()],
            tty: true,
            cols: 80,
            rows: 24,
            env: vec![],
            cwd: None,
        };
        rt.spawn(relay_exec(
            3,
            source,
            "daemon".into(),
            "local".into(),
            ExecOpen::Open(spec),
            tx,
            None,
            ctrl_rx,
            Arc::new(Mutex::new(None)),
            detach,
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        // Prove the relay is live, then drop the pane.
        frames_tx
            .blocking_send(ExecFrame::Stdout(b"up".to_vec()))
            .unwrap();
        assert!(matches!(rx.blocking_recv(), Some(PaneEvent::Output(3, _))));
        drop(ctrl_tx);
        // The relay ends on PaneGone; give it a beat, then assert no kill.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            kills.lock().unwrap().is_empty(),
            "a detached pane's drop must keep the session running"
        );
    }

    #[test]
    fn backpressure_does_not_deadlock_on_a_flood() {
        if !cfg!(unix) {
            return;
        }
        // A chatty child must not block the reader; we drain a bounded window
        // and drop the pane (reader thread exits when the channel sender errors).
        let (tx, mut rx) = tokio_mpsc::channel(1024);
        let mut pane = PtyPane::spawn_with_env(
            0,
            &sh("yes thegn | head -c 200000"),
            None,
            &[],
            24,
            80,
            tx,
            None,
        )
        .unwrap();
        let exited = drain_until_exit(&mut pane, &mut rx, 5000);
        assert!(
            exited,
            "flood should drain and the child should exit cleanly"
        );
        // The flood scrolled through the grid; some visible row holds the token.
        let emu = pane.emulator();
        let (rows, _) = emu.size();
        let seen = (0..rows).any(|r| emu.row_text(r).unwrap_or_default().contains("thegn"));
        assert!(
            seen,
            "expected the repeated token somewhere in the visible grid"
        );
    }

    #[test]
    fn dropping_a_pane_reaps_a_sighup_ignoring_child() {
        if !cfg!(unix) {
            return;
        }
        // THE regression this Drop exists for. Closing the PTY master SIGHUPs
        // the child, which is why dropping a pane appeared to kill it — but a
        // program that traps SIGHUP just keeps running with its slave fds open
        // and the reader thread parked in wait(). yazi does exactly this, and
        // the file drawer leaked one live yazi per pool eviction (hundreds of
        // processes, GBs of RSS) until the pane started reaping explicitly.
        //
        // `trap '' HUP` is the minimal stand-in for that class of program.
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let pane =
            PtyPane::spawn_with_env(0, &sh("trap '' HUP; sleep 30"), None, &[], 24, 80, tx, None)
                .unwrap();
        let pid = pane.pid.expect("a PTY pane knows its child pid");
        // Let the shell install the trap before we tear the pane down.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            crate::platform::pid_alive(pid as i64),
            "the child should be running before the pane is dropped"
        );

        drop(pane);

        // SIGTERM delivery + exit is not instantaneous; poll rather than sleep
        // a fixed amount, so the test is neither flaky nor slow.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while crate::platform::pid_alive(pid as i64) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let alive = crate::platform::pid_alive(pid as i64);
        if alive {
            crate::platform::GroupHandle::from_pid(pid as i32).terminate();
        }
        assert!(
            !alive,
            "a SIGHUP-ignoring child must not outlive its pane (pid {pid} still alive)"
        );
    }

    #[test]
    fn reconnect_backoff_grows_and_caps() {
        // Exponential in `dead`, from the 250ms base, capped at 5s.
        assert_eq!(reconnect_backoff_ms(0), 250);
        assert_eq!(reconnect_backoff_ms(1), 500);
        assert_eq!(reconnect_backoff_ms(2), 1_000);
        assert_eq!(reconnect_backoff_ms(3), 2_000);
        assert_eq!(reconnect_backoff_ms(4), 4_000);
        // 8s would exceed the cap; clamps to 5s and stays there (no overflow at
        // absurd counts either).
        assert_eq!(reconnect_backoff_ms(5), 5_000);
        assert_eq!(reconnect_backoff_ms(64), 5_000);
    }

    /// Regression: scrollback replayed right after (re)attach must NOT count as
    /// progress, or a flapping session resets the reconnect budget forever. A
    /// session that emits output *inside* the grace window and then drops must
    /// report `progressed: false`.
    #[test]
    fn replayed_scrollback_is_not_progress() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let (frames_tx, frames_rx) = tokio_mpsc::channel::<ExecFrame>(64);
        let (prov_ctrl_tx, _prov_ctrl_rx) = tokio_mpsc::channel::<ExecControl>(64);
        let (_sid_tx, sid_rx) = tokio::sync::watch::channel::<Option<String>>(None);
        let cell = Arc::new(Mutex::new(None));
        let session = ExecSession {
            frames: frames_rx,
            control: prov_ctrl_tx,
            session_id: sid_rx,
        };
        let cell_task = cell.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<SessionEnd>();
        rt.spawn(async move {
            let (_ctrl_keepalive, mut ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
            // A long grace so the replay burst below is unambiguously "inside" it.
            let end = relay_session(
                7,
                session,
                &tx,
                None,
                &mut ctrl_rx,
                &cell_task,
                std::time::Duration::from_secs(3600),
            )
            .await;
            let _ = done_tx.send(end); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        });

        // Replay burst arrives immediately (well within the grace window).
        frames_tx
            .blocking_send(ExecFrame::Stdout(b"replayed-scrollback".to_vec()))
            .unwrap();
        assert!(matches!(rx.blocking_recv(), Some(PaneEvent::Output(7, _))));
        // Socket drops right after the replay: this is exactly the flapping
        // case — it must report NO progress so `dead` can increment.
        drop(frames_tx);
        assert_eq!(
            done_rx.recv_timeout(std::time::Duration::from_secs(2)),
            Ok(SessionEnd::Dropped { progressed: false }),
            "replay-then-drop must not count as progress"
        );
    }

    /// The complement: output that arrives AFTER the grace window is genuine
    /// progress and resets the reconnect budget.
    #[test]
    fn post_grace_output_is_progress() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let (frames_tx, frames_rx) = tokio_mpsc::channel::<ExecFrame>(64);
        let (prov_ctrl_tx, _prov_ctrl_rx) = tokio_mpsc::channel::<ExecControl>(64);
        let (_sid_tx, sid_rx) = tokio::sync::watch::channel::<Option<String>>(None);
        let session = ExecSession {
            frames: frames_rx,
            control: prov_ctrl_tx,
            session_id: sid_rx,
        };
        let cell = Arc::new(Mutex::new(None));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<SessionEnd>();
        rt.spawn(async move {
            let (_ctrl_keepalive, mut ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
            let end = relay_session(
                7,
                session,
                &tx,
                None,
                &mut ctrl_rx,
                &cell,
                std::time::Duration::from_millis(50),
            )
            .await;
            let _ = done_tx.send(end); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        });
        // Wait out the (short) grace, then emit — this is live output, not replay.
        std::thread::sleep(std::time::Duration::from_millis(120));
        frames_tx
            .blocking_send(ExecFrame::Stdout(b"live".to_vec()))
            .unwrap();
        assert!(matches!(rx.blocking_recv(), Some(PaneEvent::Output(7, _))));
        drop(frames_tx);
        assert_eq!(
            done_rx.recv_timeout(std::time::Duration::from_secs(2)),
            Ok(SessionEnd::Dropped { progressed: true }),
            "output past the grace window must count as progress"
        );
    }

    /// Regression: a wedged child that stops producing events without exiting
    /// must NOT hang `drain_until_exit` forever — it must return `false` near
    /// the deadline. (Old code parked in `blocking_recv()` with no timeout.)
    #[test]
    fn drain_until_exit_honors_deadline_when_wedged() {
        // A stream pane with a live-but-silent channel: the sender is held so
        // the receiver never disconnects, and nothing is ever sent — the
        // "wedged child" case. `blocking_recv()` would park here forever.
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel::<ExecControl>(8);
        let mut pane = PtyPane::test_stream(ctrl_tx, 24, 80);
        let (_tx_keepalive, mut rx) = tokio_mpsc::channel::<PaneEvent>(8);

        let start = std::time::Instant::now();
        let exited = drain_until_exit(&mut pane, &mut rx, 200);
        let elapsed = start.elapsed();
        assert!(
            !exited,
            "a wedged child must report no exit at the deadline"
        );
        assert!(
            elapsed >= std::time::Duration::from_millis(180),
            "must actually wait for the deadline, not return early: {elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "must return promptly at the deadline, not hang: {elapsed:?}"
        );
    }

    /// A source whose attach NEVER completes: isolates the spawn-time
    /// `session_cell` seeding from any relay progress.
    struct PendingAttachSource;

    impl crate::pane_source::ExecSource for PendingAttachSource {
        fn open<'a>(
            &'a self,
            _spec: &'a thegn_svc::provider::ExecSpec,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(async { Err(anyhow::anyhow!("not used")) })
        }
        fn attach<'a>(
            &'a self,
            _session: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures::future::BoxFuture<'a, Result<ExecSession>> {
            Box::pin(std::future::pending())
        }
    }

    /// THE-85's drain-side AlreadyShown dedup reads `provider_session()`
    /// batch by batch, and two spec batches for one worktree can drain back
    /// to back — so an attach pane must publish its session id the moment it
    /// exists, not when the relay's connect completes. A pre-announce window
    /// here would let the same live agent session attach into two tabs.
    #[test]
    fn attach_pane_publishes_its_session_id_at_spawn_time() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(8);
        let pane = PtyPane::spawn_stream(
            11,
            Arc::new(PendingAttachSource),
            "daemon".into(),
            "local".into(),
            ExecOpen::Attach {
                session: "live-sid".into(),
                cols: 80,
                rows: 24,
                fallback: ExecFallback::Prepared(thegn_svc::provider::ExecSpec {
                    argv: vec!["/bin/sh".into()],
                    tty: true,
                    cols: 80,
                    rows: 24,
                    env: vec![],
                    cwd: None,
                }),
            },
            "pi".into(),
            24,
            80,
            tx,
            None,
            rt.handle(),
            None,
        );
        assert_eq!(
            pane.provider_session().map(|ps| ps.session),
            Some("live-sid".into()),
            "attach sid must be visible synchronously at spawn (no relay window)"
        );
    }

    #[test]
    fn dropping_a_pane_returns_without_the_grace_sleep() {
        if !cfg!(target_os = "linux") || crate::platform::pty_term_grace().is_zero() {
            return;
        }
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let pane =
            PtyPane::spawn_with_env(0, &sh("trap '' HUP; sleep 30"), None, &[], 24, 80, tx, None)
                .unwrap();
        let pid = pane.pid.expect("a PTY pane knows its child pid");
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            crate::platform::pid_alive(pid as i64),
            "the child should be running before the pane is dropped"
        );

        let started = std::time::Instant::now();
        drop(pane);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(150),
            "dropping a pane blocked for {:?}",
            started.elapsed()
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while crate::platform::pid_alive(pid as i64) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            !crate::platform::pid_alive(pid as i64),
            "detached reaper left the SIGHUP-ignoring child alive (pid {pid})"
        );
    }

    struct DropThreadEmulator(std::sync::mpsc::Sender<Option<String>>);

    impl Drop for DropThreadEmulator {
        fn drop(&mut self) {
            self.0
                .send(std::thread::current().name().map(str::to_owned))
                .unwrap();
        }
    }

    impl crate::emulator::PaneEmulator for DropThreadEmulator {
        fn advance(&mut self, _bytes: &[u8]) {}

        fn resize(&mut self, _rows: u16, _cols: u16) {}

        fn size(&self) -> (u16, u16) {
            (0, 0)
        }

        fn cell(&self, _row: u16, _col: u16) -> Option<crate::emulator::GridCell> {
            None
        }

        fn cursor(&self) -> (u16, u16) {
            (0, 0)
        }
    }

    #[test]
    fn dropping_a_pane_releases_its_emulator_off_loop() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let mut pane =
            PtyPane::spawn_with_env(0, &sh("sleep 30"), None, &[], 24, 80, tx, None).unwrap();
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        pane.emulator = Box::new(DropThreadEmulator(dropped_tx));

        drop(pane);
        assert_eq!(
            dropped_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .as_deref(),
            Some("thegn-pty-reap")
        );
    }

    #[test]
    fn dropping_a_pane_releases_the_real_pty_master_after_reap_off_loop() {
        if !cfg!(unix) {
            return;
        }
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(64);
        let mut pane =
            PtyPane::spawn_with_env(0, &sh("sleep 30"), None, &[], 24, 80, tx, None).unwrap();
        let process = pane
            .child_process
            .as_ref()
            .expect("a PTY pane owns its child process")
            .clone();
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        let master = match &mut pane.io {
            PaneIo::Pty { master, .. } => master.take().expect("PTY pane owns its master"),
            PaneIo::Stream { .. } => panic!("spawn_with_env creates a PTY pane"),
        };
        let witness = pty_drop_witness::DropWitnessMaster::new(
            master,
            Box::new(move || {
                dropped_tx
                    .send((
                        std::thread::current().name().map(str::to_owned),
                        process.is_complete(),
                    ))
                    .unwrap();
            }),
        );
        match &mut pane.io {
            PaneIo::Pty { master, .. } => *master = Some(Box::new(witness)),
            PaneIo::Stream { .. } => panic!("spawn_with_env creates a PTY pane"),
        }

        drop(pane);
        assert_eq!(
            dropped_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            (Some("thegn-pty-reap".to_owned()), true),
            "the real PTY master must close on the reaper thread after child reap"
        );
    }
}
