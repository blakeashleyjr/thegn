//! Durable state for prompt-first provisioning.
//!
//! A journal is stored at `$XDG_STATE_HOME/thegn/provider/deferred/<id>.json`
//! with version `1` and the fields `worktree`, `env`, `state`, `step`,
//! `detail`, and `updated_ms`. `state` is `pending`, `failed`, or `cancelled`;
//! details are control-free and at most 240 characters. Writes are atomic and
//! owner-only. The sibling `<id>.lock` is never removed. Callers acquire the
//! run lease before the sandbox lock; a lease is only tried while the sandbox
//! lock is held, and blocking acquisition happens only after that lock drops.
//!
//! The run lease is held for a whole deferred run, so it cannot serialize a
//! cancel against that run. Every journal mutation (write, clear, cancel and
//! the runner's conditional failure write) instead holds the short sibling
//! journal lock `<id>.jlock` for its read-modify-write; it is never held across
//! provider I/O and is never removed. A cancel over an unparseable journal keeps
//! the original bytes as `<id>.json.corrupt` before atomically replacing the
//! active journal with a cancelled one.

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::envplan::MarkerState;

const REL: &str = "provider/deferred";
const INITIAL_REL: &str = "provider/initial";
const MAX_JOURNAL_BYTES: usize = 16 * 1024;
const MAX_DETAIL_CHARS: usize = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeferredState {
    Pending,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub v: u32,
    pub worktree: String,
    pub env: String,
    pub state: DeferredState,
    pub step: String,
    pub detail: String,
    pub updated_ms: i64,
}

/// Durable checkpoint for the initial provider create and repository seed.
/// This is separate from [`Journal`], which tracks deferred setup after seed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitialPhase {
    CreateIntent,
    Created,
    Seeded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitialAttempt {
    pub v: u32,
    pub worktree: String,
    pub env: String,
    /// The provider's resolved sandbox identity; also the stable create key.
    pub sandbox: String,
    /// The provider implementation and value-free account custody namespace.
    pub provider: String,
    pub account: String,
    /// The exact provider object returned by create, once acknowledged.
    pub object: Option<String>,
    pub phase: InitialPhase,
    pub updated_ms: i64,
}

impl InitialAttempt {
    pub fn create_intent(
        worktree: &str,
        env: &str,
        sandbox: &str,
        provider: &str,
        account: &str,
    ) -> Self {
        Self {
            v: 1,
            worktree: worktree.to_string(),
            env: env.to_string(),
            sandbox: sandbox.to_string(),
            provider: provider.to_string(),
            account: account.to_string(),
            object: None,
            phase: InitialPhase::CreateIntent,
            updated_ms: crate::util::now_ms(),
        }
    }

    pub fn advance(&mut self, phase: InitialPhase) {
        self.phase = phase;
        self.updated_ms = crate::util::now_ms();
    }
}

impl Journal {
    pub fn pending(worktree: &str, env: &str) -> Self {
        Journal {
            v: 1,
            worktree: worktree.to_string(),
            env: env.to_string(),
            state: DeferredState::Pending,
            step: String::new(),
            detail: String::new(),
            updated_ms: crate::util::now_ms(),
        }
    }

    pub fn failed(worktree: &str, env: &str, step: &str, detail: &str) -> Self {
        Journal {
            v: 1,
            worktree: worktree.to_string(),
            env: env.to_string(),
            state: DeferredState::Failed,
            step: strip_controls(step),
            detail: strip_controls(detail)
                .chars()
                .take(MAX_DETAIL_CHARS)
                .collect(),
            updated_ms: crate::util::now_ms(),
        }
    }
}

fn strip_controls(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

fn invalid_id() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "deferred provisioning id must match [A-Za-z0-9._-]{1,200} and not start with '.'",
    )
}

fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 200
        && !bytes.starts_with(b".")
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn default_dir() -> PathBuf {
    crate::util::xdg_state_home().join("thegn").join(REL)
}

fn open_default_dir() -> io::Result<crate::fsperm::PrivateDir> {
    let anchor = crate::util::xdg_state_home().join("thegn");
    std::fs::create_dir_all(&anchor)?;
    crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new(REL))
}

fn default_initial_dir() -> PathBuf {
    crate::util::xdg_state_home()
        .join("thegn")
        .join(INITIAL_REL)
}

fn open_initial_dir() -> io::Result<crate::fsperm::PrivateDir> {
    let anchor = crate::util::xdg_state_home().join("thegn");
    std::fs::create_dir_all(&anchor)?;
    crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new(INITIAL_REL))
}

fn open_existing_initial_dir() -> io::Result<Option<crate::fsperm::PrivateDir>> {
    let anchor = crate::util::xdg_state_home().join("thegn");
    let rel = Path::new(INITIAL_REL);
    let Some(private) = crate::fsperm::open_existing_dir_beneath(&anchor, rel)? else {
        return Ok(None);
    };
    private.restrict_to_owner()?;
    Ok(Some(private))
}

fn open_existing(dir: &Path) -> io::Result<Option<crate::fsperm::PrivateDir>> {
    match crate::fsperm::open_private_dir(dir) {
        Ok(private) => Ok(Some(private)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn unreadable_journal() -> Journal {
    let mut journal = Journal::pending("", "");
    journal.detail = "unreadable journal".into();
    journal
}

/// What is on disk for one id: nothing, a parsed journal, or a file that could
/// not be read or parsed.
enum Stored {
    Absent,
    Real(Journal),
    Unreadable,
}

impl Stored {
    fn into_journal(self) -> Option<Journal> {
        match self {
            Stored::Absent => None,
            Stored::Real(journal) => Some(journal),
            Stored::Unreadable => Some(unreadable_journal()),
        }
    }
}

fn load_private(private: &crate::fsperm::PrivateDir, id: &str) -> Stored {
    let mut file = match private.open_regular_nofollow(&format!("{id}.json")) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Stored::Absent,
        Err(_) => return Stored::Unreadable,
    };
    let mut bytes = Vec::new();
    if file
        .by_ref()
        .take((MAX_JOURNAL_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > MAX_JOURNAL_BYTES
    {
        return Stored::Unreadable;
    }
    match serde_json::from_slice::<Journal>(&bytes) {
        Ok(journal) if journal.v == 1 => Stored::Real(journal),
        Ok(_) | Err(_) => Stored::Unreadable,
    }
}

fn read_private(private: &crate::fsperm::PrivateDir, id: &str) -> Option<Journal> {
    load_private(private, id).into_journal()
}

pub fn read(id: &str) -> Option<Journal> {
    read_in(&default_dir(), id)
}

pub fn read_in(dir: &Path, id: &str) -> Option<Journal> {
    if !valid_id(id) {
        return None;
    }
    match open_existing(dir) {
        Ok(Some(private)) => read_private(&private, id),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(
                target: "thegn::provision",
                path = %dir.display(),
                %error,
                "ignoring deferred provisioning journals in non-private directory"
            );
            None
        }
    }
}

fn write_private(
    private: &crate::fsperm::PrivateDir,
    id: &str,
    journal: &Journal,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(journal).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("serialize journal: {error}"),
        )
    })?;
    private
        .write_owner_only_atomic(&format!("{id}.json"), &bytes)
        .map(|_| ())
}

/// The short lock serializing journal mutations for one id. Held only for a
/// read-modify-write of `<id>.json`, never across provider I/O.
struct JournalLock {
    _file: std::fs::File,
}

fn journal_lock(private: &crate::fsperm::PrivateDir, id: &str) -> io::Result<JournalLock> {
    let file = private.open_or_create_regular_nofollow(&format!("{id}.jlock"))?;
    file.lock()?;
    Ok(JournalLock { _file: file })
}

fn open_dir_in(dir: &Path) -> io::Result<crate::fsperm::PrivateDir> {
    crate::fsperm::ensure_private_dir(dir)?;
    crate::fsperm::open_private_dir(dir)
}

fn write_locked(
    private: &crate::fsperm::PrivateDir,
    id: &str,
    journal: &Journal,
) -> io::Result<()> {
    let _lock = journal_lock(private, id)?;
    write_private(private, id, journal)
}

pub fn write(id: &str, journal: &Journal) -> io::Result<()> {
    if !valid_id(id) {
        return Err(invalid_id());
    }
    write_locked(&open_default_dir()?, id, journal)
}

pub fn write_in(dir: &Path, id: &str, journal: &Journal) -> io::Result<()> {
    if !valid_id(id) {
        return Err(invalid_id());
    }
    write_locked(&open_dir_in(dir)?, id, journal)
}

pub fn clear(id: &str) -> io::Result<bool> {
    clear_in(&default_dir(), id)
}

pub fn clear_in(dir: &Path, id: &str) -> io::Result<bool> {
    if !valid_id(id) {
        return Err(invalid_id());
    }
    let Some(private) = open_existing(dir)? else {
        return Ok(false);
    };
    let _lock = journal_lock(&private, id)?;
    private.remove_file(&format!("{id}.json"))
}

/// Record a failed deferred run unless the journal was cancelled meanwhile.
/// The check and the write happen under the journal lock, so a concurrent
/// cancel either lands first (and wins) or sees the failed journal. Returns
/// whether the failure was written.
pub fn fail_unless_cancelled(id: &str, failed: &Journal) -> io::Result<bool> {
    if !valid_id(id) {
        return Err(invalid_id());
    }
    fail_unless_cancelled_private(&open_default_dir()?, id, failed)
}

pub fn fail_unless_cancelled_in(dir: &Path, id: &str, failed: &Journal) -> io::Result<bool> {
    if !valid_id(id) {
        return Err(invalid_id());
    }
    fail_unless_cancelled_private(&open_dir_in(dir)?, id, failed)
}

fn fail_unless_cancelled_private(
    private: &crate::fsperm::PrivateDir,
    id: &str,
    failed: &Journal,
) -> io::Result<bool> {
    let _lock = journal_lock(private, id)?;
    if let Stored::Real(journal) = load_private(private, id)
        && journal.state == DeferredState::Cancelled
    {
        return Ok(false);
    }
    write_private(private, id, failed)?;
    Ok(true)
}

pub fn cancel(id: &str) -> io::Result<bool> {
    cancel_in(&default_dir(), id)
}

pub fn cancel_in(dir: &Path, id: &str) -> io::Result<bool> {
    if !valid_id(id) {
        return Err(invalid_id());
    }
    let private = match open_existing(dir) {
        Ok(Some(private)) => private,
        Ok(None) => return Ok(false),
        Err(error) => {
            tracing::warn!(
                target: "thegn::provision",
                path = %dir.display(),
                %error,
                "ignoring deferred provisioning journals in non-private directory"
            );
            return Ok(false);
        }
    };
    cancel_private(&private, id)
}

fn cancel_private(private: &crate::fsperm::PrivateDir, id: &str) -> io::Result<bool> {
    cancel_private_with(private, id, write_private)
}

fn cancel_private_with<F>(
    private: &crate::fsperm::PrivateDir,
    id: &str,
    write: F,
) -> io::Result<bool>
where
    F: FnOnce(&crate::fsperm::PrivateDir, &str, &Journal) -> io::Result<()>,
{
    let _lock = journal_lock(private, id)?;
    let mut journal = match load_private(private, id) {
        Stored::Absent => return Ok(false),
        Stored::Real(journal) => journal,
        Stored::Unreadable => {
            // Keep both the active name and the original bytes until the
            // cancelled replacement is atomically published.
            let mut original = private.open_regular_nofollow(&format!("{id}.json"))?;
            let mut bytes = Vec::new();
            original.read_to_end(&mut bytes)?;
            private.write_owner_only_atomic(&format!("{id}.json.corrupt"), &bytes)?;
            unreadable_journal()
        }
    };
    if journal.state == DeferredState::Pending {
        journal.state = DeferredState::Cancelled;
        journal.updated_ms = crate::util::now_ms();
        write(private, id, &journal)?;
    }
    Ok(true)
}

#[derive(Debug)]
pub struct RunLease {
    _file: std::fs::File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseWait {
    Try,
    Block,
}

fn lease_private(
    private: &crate::fsperm::PrivateDir,
    id: &str,
    wait: LeaseWait,
) -> io::Result<Option<RunLease>> {
    let file = private.open_or_create_regular_nofollow(&format!("{id}.lock"))?;
    match wait {
        LeaseWait::Try => match file.try_lock() {
            Ok(()) => Ok(Some(RunLease { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        },
        LeaseWait::Block => {
            file.lock()?;
            Ok(Some(RunLease { _file: file }))
        }
    }
}

pub fn run_lease(id: &str, wait: LeaseWait) -> io::Result<Option<RunLease>> {
    if !valid_id(id) {
        return Err(invalid_id());
    }
    lease_private(&open_default_dir()?, id, wait)
}

pub fn run_lease_in(dir: &Path, id: &str, wait: LeaseWait) -> io::Result<Option<RunLease>> {
    if !valid_id(id) {
        return Err(invalid_id());
    }
    crate::fsperm::ensure_private_dir(dir)?;
    lease_private(&crate::fsperm::open_private_dir(dir)?, id, wait)
}

fn valid_initial(attempt: &InitialAttempt) -> bool {
    attempt.v == 1
        && valid_id(&attempt.sandbox)
        && attempt.worktree.len() <= 4096
        && attempt.env.len() <= 200
        && !attempt.provider.is_empty()
        && attempt.provider.len() <= 200
        && !attempt.account.is_empty()
        && attempt.account.len() <= 200
        && attempt
            .object
            .as_ref()
            .is_none_or(|object| valid_id(object))
        && (attempt.phase == InitialPhase::CreateIntent || attempt.object.is_some())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitialReplayAction {
    Create,
    AdoptListed,
    Resume(String),
}

/// Decide whether a provider listing can safely satisfy a persisted initial
/// attempt. Ambiguous generic same-name resources are never adopted. A refusal
/// names the command that clears the attempt.
pub fn initial_replay_action(
    attempt: &InitialAttempt,
    listed_object: Option<&str>,
) -> io::Result<InitialReplayAction> {
    let invalid = || {
        let sandbox = &attempt.sandbox;
        let worktree = &attempt.worktree;
        let remedy = if listed_object.is_some() {
            format!(
                "the provider lists a sandbox with that name that this attempt cannot prove it \
                 created; check it first, then `thegn env down --worktree {worktree}` destroys it \
                 and clears the attempt"
            )
        } else {
            format!(
                "the provider no longer lists the sandbox this attempt created; run `thegn env \
                 down --worktree {worktree}` to clear the attempt, then retry"
            )
        };
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("initial provider object is unverified for sandbox {sandbox}: {remedy}"),
        )
    };
    match (attempt.phase, listed_object) {
        (InitialPhase::CreateIntent, None) => Ok(InitialReplayAction::Create),
        (InitialPhase::CreateIntent, Some(_)) if attempt.provider == "machine0" => {
            Ok(InitialReplayAction::AdoptListed)
        }
        (InitialPhase::CreateIntent, Some(_)) => Err(invalid()),
        (InitialPhase::Created | InitialPhase::Seeded, Some(object))
            if attempt.object.as_deref() == Some(object) =>
        {
            Ok(InitialReplayAction::Resume(object.to_string()))
        }
        _ => Err(invalid()),
    }
}

pub fn read_initial_result(sandbox: &str) -> io::Result<Option<InitialAttempt>> {
    if !valid_id(sandbox) {
        return Ok(None);
    }
    let Some(private) = open_existing_initial_dir()? else {
        return Ok(None);
    };
    read_initial_private(&private, sandbox)
}

fn read_initial_private(
    private: &crate::fsperm::PrivateDir,
    sandbox: &str,
) -> io::Result<Option<InitialAttempt>> {
    let mut file = match private.open_regular_nofollow(&format!("{sandbox}.json")) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.by_ref()
        .take((MAX_JOURNAL_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_JOURNAL_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "initial attempt is oversized",
        ));
    }
    let attempt = serde_json::from_slice::<InitialAttempt>(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if !valid_initial(&attempt) || attempt.sandbox != sandbox {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "initial attempt key mismatch",
        ));
    }
    Ok(Some(attempt))
}

pub fn read_initial_in(dir: &Path, sandbox: &str) -> io::Result<Option<InitialAttempt>> {
    if !valid_id(sandbox) {
        return Ok(None);
    }
    let private = match open_existing(dir) {
        Ok(Some(private)) => private,
        Ok(None) => return Ok(None),
        Err(error) => return Err(error),
    };
    read_initial_private(&private, sandbox)
}

pub fn write_initial(sandbox: &str, attempt: &InitialAttempt) -> io::Result<()> {
    write_initial_in(&default_initial_dir(), sandbox, attempt)
}

pub fn write_initial_in(dir: &Path, sandbox: &str, attempt: &InitialAttempt) -> io::Result<()> {
    if !valid_id(sandbox) || !valid_initial(attempt) || sandbox != attempt.sandbox {
        return Err(invalid_id());
    }
    let private = if dir == default_initial_dir() {
        open_initial_dir()?
    } else {
        crate::fsperm::ensure_private_dir(dir)?;
        crate::fsperm::open_private_dir(dir)?
    };
    let bytes = serde_json::to_vec(attempt).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("serialize initial attempt: {error}"),
        )
    })?;
    private
        .write_owner_only_atomic(&format!("{sandbox}.json"), &bytes)
        .map(|_| ())
}

pub fn clear_initial(sandbox: &str) -> io::Result<bool> {
    clear_initial_in(&default_initial_dir(), sandbox)
}

pub fn clear_initial_in(dir: &Path, sandbox: &str) -> io::Result<bool> {
    if !valid_id(sandbox) {
        return Err(invalid_id());
    }
    let Some(private) = open_existing(dir)? else {
        return Ok(false);
    };
    private.remove_file(&format!("{sandbox}.json"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentGate {
    Go,
    Wait,
    GoWithWarning,
}

/// None → Go; Pending | Cancelled → Wait; Failed → GoWithWarning.
pub fn agent_gate(journal: Option<&Journal>) -> AgentGate {
    match journal.map(|journal| journal.state) {
        None => AgentGate::Go,
        Some(DeferredState::Pending | DeferredState::Cancelled) => AgentGate::Wait,
        Some(DeferredState::Failed) => AgentGate::GoWithWarning,
    }
}

pub fn is_agent_choice(cfg: &crate::config::Config, choice: &str) -> bool {
    choice != "shell"
        && cfg
            .agent_command(choice)
            .is_some_and(|command| command.trim() != "__shell__")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    All,
    Foreground,
    Deferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseAction {
    ShortCircuit,
    RunAll,
    RunForeground,
    RunDeferred,
    WaitThenRunDeferred,
    ReportPending,
    AlreadyDone,
    Abandon,
}

pub fn phase_action(phase: Phase, marker: Option<MarkerState>) -> PhaseAction {
    match (phase, marker) {
        (Phase::All, None) => PhaseAction::RunAll,
        (Phase::All, Some(MarkerState::Done)) => PhaseAction::ShortCircuit,
        (Phase::All, Some(MarkerState::Deferred)) => PhaseAction::WaitThenRunDeferred,
        (Phase::Foreground, None) => PhaseAction::RunForeground,
        (Phase::Foreground, Some(MarkerState::Done)) => PhaseAction::ShortCircuit,
        (Phase::Foreground, Some(MarkerState::Deferred)) => PhaseAction::ReportPending,
        (Phase::Deferred, None) => PhaseAction::Abandon,
        (Phase::Deferred, Some(MarkerState::Done)) => PhaseAction::AlreadyDone,
        (Phase::Deferred, Some(MarkerState::Deferred)) => PhaseAction::RunDeferred,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeferredOutcome {
    pub cancelled: bool,
    pub failed: bool,
    pub checkpoint_planned: bool,
    pub checkpoint_ok: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalAction {
    Clear,
    MarkFailed,
    Keep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TailAction {
    pub reconcile_credential: bool,
    pub write_done_marker: bool,
    pub journal: JournalAction,
}

pub fn deferred_tail(outcome: DeferredOutcome) -> TailAction {
    if outcome.cancelled {
        return TailAction {
            reconcile_credential: false,
            write_done_marker: false,
            journal: JournalAction::Keep,
        };
    }
    if outcome.failed {
        return TailAction {
            reconcile_credential: outcome.checkpoint_planned && outcome.checkpoint_ok,
            write_done_marker: false,
            journal: JournalAction::MarkFailed,
        };
    }
    TailAction {
        reconcile_credential: outcome.checkpoint_planned,
        write_done_marker: true,
        journal: JournalAction::Clear,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn journal_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("journal test directory");
        crate::fsperm::ensure_private_dir(dir.path()).expect("private journal test directory");
        dir
    }

    #[test]
    fn initial_attempt_round_trips_without_sharing_deferred_journal() {
        let initial = journal_dir();
        let deferred = journal_dir();
        let mut attempt = InitialAttempt::create_intent(
            "/workspace",
            "dev",
            "sandbox-1",
            "machine0",
            "account-1",
        );
        write_initial_in(initial.path(), "sandbox-1", &attempt).unwrap();
        assert_eq!(
            read_initial_in(initial.path(), "sandbox-1").unwrap(),
            Some(attempt.clone())
        );
        assert!(read_in(deferred.path(), "sandbox-1").is_none());

        attempt.advance(InitialPhase::Created);
        attempt.object = Some("sandbox-1".to_string());
        write_initial_in(initial.path(), "sandbox-1", &attempt).unwrap();
        attempt.advance(InitialPhase::Seeded);
        write_initial_in(initial.path(), "sandbox-1", &attempt).unwrap();
        write_in(deferred.path(), "sandbox-1", &pending()).unwrap();
        assert_eq!(
            read_initial_in(initial.path(), "sandbox-1").unwrap(),
            Some(attempt)
        );
        assert!(read_in(deferred.path(), "sandbox-1").is_some());
        assert!(clear_initial_in(initial.path(), "sandbox-1").unwrap());
        assert!(
            read_initial_in(initial.path(), "sandbox-1")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn reading_default_initial_result_does_not_create_state_directories() {
        let state = crate::testenv::IsolatedState::new();
        assert_eq!(read_initial_result("sandbox-1").unwrap(), None);
        assert!(!state.state_home().join("thegn").exists());
    }

    #[test]
    fn reading_default_initial_result_rejects_symlinked_provider_component() {
        let state = crate::testenv::IsolatedState::new();
        let thegn_dir = state.state_home().join("thegn");
        crate::fsperm::ensure_private_dir(&thegn_dir).unwrap();
        let outside = tempfile::tempdir().expect("outside provider state");
        let initial = outside.path().join("initial");
        let attempt = InitialAttempt::create_intent(
            "/workspace",
            "dev",
            "sandbox-1",
            "machine0",
            "account-1",
        );
        write_initial_in(&initial, "sandbox-1", &attempt).unwrap();
        if crate::fsperm::create_symlink(outside.path(), &thegn_dir.join("provider"), true).is_err()
        {
            return;
        }
        let error = read_initial_result("sandbox-1").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn reading_default_initial_result_rejects_dangling_provider_symlink() {
        let state = crate::testenv::IsolatedState::new();
        let thegn_dir = state.state_home().join("thegn");
        crate::fsperm::ensure_private_dir(&thegn_dir).unwrap();
        let missing = state.state_home().join("missing-provider");
        if crate::fsperm::create_symlink(&missing, &thegn_dir.join("provider"), true).is_err() {
            return;
        }
        let error = read_initial_result("sandbox-1").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn replay_reconciles_only_provider_proven_create_custody() {
        let mut attempt = InitialAttempt::create_intent(
            "/workspace",
            "dev",
            "sandbox-1",
            "machine0",
            "account-1",
        );
        assert_eq!(
            initial_replay_action(&attempt, None).unwrap(),
            InitialReplayAction::Create
        );
        assert_eq!(
            initial_replay_action(&attempt, Some("sandbox-1")).unwrap(),
            InitialReplayAction::AdoptListed
        );
        attempt.provider = "fly".to_string();
        assert_eq!(
            initial_replay_action(&attempt, Some("sandbox-1"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn replay_requires_the_exact_created_object_before_seed_resume() {
        let mut attempt = InitialAttempt::create_intent(
            "/workspace",
            "dev",
            "sandbox-1",
            "machine0",
            "account-1",
        );
        attempt.object = Some("provider-object-1".to_string());
        attempt.advance(InitialPhase::Created);
        assert_eq!(
            initial_replay_action(&attempt, Some("provider-object-1")).unwrap(),
            InitialReplayAction::Resume("provider-object-1".to_string())
        );
        assert!(initial_replay_action(&attempt, Some("provider-object-2")).is_err());
        assert!(initial_replay_action(&attempt, None).is_err());
        let message = initial_replay_action(&attempt, None)
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("thegn env down --worktree /workspace"),
            "{message}"
        );
    }

    #[test]
    fn initial_attempt_rejects_corrupt_oversized_and_wrong_key_records() {
        let dir = journal_dir();
        let path = dir.path().join("sandbox-1.json");
        std::fs::write(&path, b"{").unwrap();
        assert_eq!(
            read_initial_in(dir.path(), "sandbox-1").unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );

        std::fs::write(&path, vec![b'x'; MAX_JOURNAL_BYTES + 1]).unwrap();
        assert_eq!(
            read_initial_in(dir.path(), "sandbox-1").unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );

        let mut attempt = InitialAttempt::create_intent(
            "/workspace",
            "dev",
            "sandbox-1",
            "machine0",
            "account-1",
        );
        attempt.sandbox = "sandbox-2".to_string();
        let bytes = serde_json::to_vec(&attempt).unwrap();
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(
            read_initial_in(dir.path(), "sandbox-1").unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    fn pending() -> Journal {
        Journal::pending("/workspace", "dev")
    }

    #[test]
    fn journal_write_read_round_trip() {
        let dir = journal_dir();
        let journal = Journal::failed("/workspace", "dev", "agents_install", "bad\nthing");
        write_in(dir.path(), "sandbox-1", &journal).unwrap();
        assert_eq!(read_in(dir.path(), "sandbox-1"), Some(journal));
    }

    #[test]
    fn clear_leaves_lock_file() {
        let dir = journal_dir();
        write_in(dir.path(), "sandbox-1", &pending()).unwrap();
        run_lease_in(dir.path(), "sandbox-1", LeaseWait::Try)
            .unwrap()
            .expect("lease");
        assert!(clear_in(dir.path(), "sandbox-1").unwrap());
        assert!(dir.path().join("sandbox-1.lock").exists());
        assert!(!dir.path().join("sandbox-1.json").exists());
    }

    #[test]
    fn cancel_flips_pending_preserves_failed_and_absent_is_false() {
        let dir = journal_dir();
        assert!(read_in(dir.path(), "sandbox-1").is_none());
        assert!(!cancel_in(dir.path(), "sandbox-1").unwrap());
        write_in(dir.path(), "sandbox-1", &pending()).unwrap();
        assert!(cancel_in(dir.path(), "sandbox-1").unwrap());
        assert_eq!(
            read_in(dir.path(), "sandbox-1").unwrap().state,
            DeferredState::Cancelled
        );
        let failed = Journal::failed("/workspace", "dev", "step", "detail");
        write_in(dir.path(), "sandbox-1", &failed).unwrap();
        assert!(cancel_in(dir.path(), "sandbox-1").unwrap());
        assert_eq!(read_in(dir.path(), "sandbox-1"), Some(failed.clone()));
        assert_eq!(
            agent_gate(read_in(dir.path(), "sandbox-1").as_ref()),
            AgentGate::GoWithWarning
        );
    }

    #[test]
    fn corrupt_journal_reads_as_pending() {
        let dir = journal_dir();
        std::fs::write(dir.path().join("sandbox-1.json"), b"not json").unwrap();
        let journal = read_in(dir.path(), "sandbox-1").unwrap();
        assert_eq!(journal.state, DeferredState::Pending);
        assert_eq!(journal.detail, "unreadable journal");
    }

    #[test]
    fn cancel_keeps_corrupt_journal_bytes_and_replaces_active_journal() {
        let dir = journal_dir();
        std::fs::write(dir.path().join("sandbox-1.json"), b"not json").unwrap();
        assert!(cancel_in(dir.path(), "sandbox-1").unwrap());
        assert_eq!(
            std::fs::read(dir.path().join("sandbox-1.json.corrupt")).unwrap(),
            b"not json"
        );
        let journal = read_in(dir.path(), "sandbox-1").unwrap();
        assert_eq!(journal.state, DeferredState::Cancelled);
        assert_eq!(journal.detail, "unreadable journal");
        // A second cancel sees a real cancelled journal and keeps the evidence.
        assert!(cancel_in(dir.path(), "sandbox-1").unwrap());
        assert_eq!(
            std::fs::read(dir.path().join("sandbox-1.json.corrupt")).unwrap(),
            b"not json"
        );
    }

    fn hold_journal_lock(dir: &Path) -> (crate::fsperm::PrivateDir, JournalLock) {
        let private = crate::fsperm::open_private_dir(dir).unwrap();
        let lock = journal_lock(&private, "sandbox-1").unwrap();
        (private, lock)
    }

    #[test]
    fn cancel_waits_for_journal_lock_and_never_resurrects_a_cleared_journal() {
        let dir = journal_dir();
        write_in(dir.path(), "sandbox-1", &pending()).unwrap();
        let (private, lock) = hold_journal_lock(dir.path());
        let path = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        let canceller = std::thread::spawn(move || {
            tx.send(cancel_in(&path, "sandbox-1").unwrap()).unwrap();
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "cancel must wait for the journal lock"
        );
        // The runner finishes and clears the journal while it holds the lock.
        assert!(private.remove_file("sandbox-1.json").unwrap());
        drop(lock);
        assert!(!rx.recv().unwrap(), "nothing left to cancel");
        canceller.join().unwrap();
        assert!(read_in(dir.path(), "sandbox-1").is_none());
    }

    #[test]
    fn clear_waits_for_journal_lock() {
        let dir = journal_dir();
        write_in(dir.path(), "sandbox-1", &pending()).unwrap();
        let (_private, lock) = hold_journal_lock(dir.path());
        let path = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        let clearer = std::thread::spawn(move || {
            tx.send(clear_in(&path, "sandbox-1").unwrap()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        drop(lock);
        assert!(rx.recv().unwrap());
        clearer.join().unwrap();
    }

    #[test]
    fn fail_unless_cancelled_keeps_a_cancel() {
        let dir = journal_dir();
        let failed = Journal::failed("/workspace", "dev", "step", "detail");
        write_in(dir.path(), "sandbox-1", &pending()).unwrap();
        assert!(cancel_in(dir.path(), "sandbox-1").unwrap());
        assert!(!fail_unless_cancelled_in(dir.path(), "sandbox-1", &failed).unwrap());
        assert_eq!(
            read_in(dir.path(), "sandbox-1").unwrap().state,
            DeferredState::Cancelled
        );
        write_in(dir.path(), "sandbox-1", &pending()).unwrap();
        assert!(fail_unless_cancelled_in(dir.path(), "sandbox-1", &failed).unwrap());
        assert_eq!(read_in(dir.path(), "sandbox-1"), Some(failed));
    }

    #[test]
    fn failed_journal_wins_when_failure_is_published_before_cancel() {
        let dir = journal_dir();
        let failed = Journal::failed("/workspace", "dev", "step", "detail");
        write_in(dir.path(), "sandbox-1", &failed).unwrap();
        assert!(cancel_in(dir.path(), "sandbox-1").unwrap());
        let stored = read_in(dir.path(), "sandbox-1").unwrap();
        assert_eq!(stored, failed);
        assert_eq!(agent_gate(Some(&stored)), AgentGate::GoWithWarning);
    }

    #[test]
    fn corrupt_cancel_write_failure_keeps_gate_waiting() {
        let dir = journal_dir();
        std::fs::write(dir.path().join("sandbox-1.json"), b"not json").unwrap();
        let private = crate::fsperm::open_private_dir(dir.path()).unwrap();
        let error = cancel_private_with(&private, "sandbox-1", |_, _, _| {
            Err(io::Error::other("injected pre-publication failure"))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(dir.path().join("sandbox-1.json").exists());
        assert_eq!(
            agent_gate(read_in(dir.path(), "sandbox-1").as_ref()),
            AgentGate::Wait
        );
        assert_eq!(
            std::fs::read(dir.path().join("sandbox-1.json.corrupt")).unwrap(),
            b"not json"
        );
    }

    #[test]
    fn failure_writer_waits_for_cancel_publication() {
        let dir = journal_dir();
        write_in(dir.path(), "sandbox-1", &pending()).unwrap();
        let failed = Journal::failed("/workspace", "dev", "step", "detail");
        let (private, lock) = hold_journal_lock(dir.path());
        let path = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            tx.send(fail_unless_cancelled_in(&path, "sandbox-1", &failed).unwrap())
                .unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        let mut cancelled = pending();
        cancelled.state = DeferredState::Cancelled;
        write_private(&private, "sandbox-1", &cancelled).unwrap();
        drop(lock);
        assert!(!rx.recv().unwrap());
        writer.join().unwrap();
        assert_eq!(
            read_in(dir.path(), "sandbox-1").unwrap().state,
            DeferredState::Cancelled
        );
    }

    #[test]
    fn non_private_directory_reads_as_absent_and_cancel_is_false() {
        let dir = journal_dir();
        // Platforms with no mode bits report Unsupported: nothing to check there.
        if crate::fsperm::set_mode_for_test(dir.path(), 0o755).is_err() {
            return;
        }
        assert!(read_in(dir.path(), "sandbox-1").is_none());
        assert!(!cancel_in(dir.path(), "sandbox-1").unwrap());
    }

    #[test]
    fn invalid_ids_are_rejected() {
        let dir = journal_dir();
        assert!(read_in(dir.path(), ".hidden").is_none());
        assert_eq!(
            write_in(dir.path(), "bad/id", &pending())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            run_lease_in(dir.path(), &"x".repeat(201), LeaseWait::Try)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn try_lease_refuses_second_holder_in_same_process() {
        let dir = journal_dir();
        let holder = run_lease_in(dir.path(), "sandbox-1", LeaseWait::Try)
            .unwrap()
            .expect("first lease");
        assert!(
            run_lease_in(dir.path(), "sandbox-1", LeaseWait::Try)
                .unwrap()
                .is_none()
        );
        drop(holder);
    }

    #[test]
    fn blocking_lease_waits_for_holder() {
        let dir = journal_dir();
        let holder = run_lease_in(dir.path(), "sandbox-1", LeaseWait::Try)
            .unwrap()
            .expect("first lease");
        let path = dir.path().to_path_buf();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(holder);
        });
        assert!(
            run_lease_in(&path, "sandbox-1", LeaseWait::Block)
                .unwrap()
                .is_some()
        );
        thread.join().unwrap();
    }

    #[test]
    fn agent_gate_table() {
        assert_eq!(agent_gate(None), AgentGate::Go);
        assert_eq!(agent_gate(Some(&pending())), AgentGate::Wait);
        let mut cancelled = pending();
        cancelled.state = DeferredState::Cancelled;
        assert_eq!(agent_gate(Some(&cancelled)), AgentGate::Wait);
        let mut failed = pending();
        failed.state = DeferredState::Failed;
        assert_eq!(agent_gate(Some(&failed)), AgentGate::GoWithWarning);
    }

    #[test]
    fn phase_action_covers_all_nine_cells() {
        assert_eq!(phase_action(Phase::All, None), PhaseAction::RunAll);
        assert_eq!(
            phase_action(Phase::All, Some(MarkerState::Done)),
            PhaseAction::ShortCircuit
        );
        assert_eq!(
            phase_action(Phase::All, Some(MarkerState::Deferred)),
            PhaseAction::WaitThenRunDeferred
        );
        assert_eq!(
            phase_action(Phase::Foreground, None),
            PhaseAction::RunForeground
        );
        assert_eq!(
            phase_action(Phase::Foreground, Some(MarkerState::Done)),
            PhaseAction::ShortCircuit
        );
        assert_eq!(
            phase_action(Phase::Foreground, Some(MarkerState::Deferred)),
            PhaseAction::ReportPending
        );
        assert_eq!(phase_action(Phase::Deferred, None), PhaseAction::Abandon);
        assert_eq!(
            phase_action(Phase::Deferred, Some(MarkerState::Done)),
            PhaseAction::AlreadyDone
        );
        assert_eq!(
            phase_action(Phase::Deferred, Some(MarkerState::Deferred)),
            PhaseAction::RunDeferred
        );
    }

    #[test]
    fn deferred_tail_covers_cancelled_failed_and_success() {
        let cases = [
            (
                DeferredOutcome {
                    cancelled: true,
                    failed: false,
                    checkpoint_planned: true,
                    checkpoint_ok: true,
                },
                TailAction {
                    reconcile_credential: false,
                    write_done_marker: false,
                    journal: JournalAction::Keep,
                },
            ),
            (
                DeferredOutcome {
                    cancelled: false,
                    failed: true,
                    checkpoint_planned: false,
                    checkpoint_ok: false,
                },
                TailAction {
                    reconcile_credential: false,
                    write_done_marker: false,
                    journal: JournalAction::MarkFailed,
                },
            ),
            (
                DeferredOutcome {
                    cancelled: false,
                    failed: true,
                    checkpoint_planned: true,
                    checkpoint_ok: true,
                },
                TailAction {
                    reconcile_credential: true,
                    write_done_marker: false,
                    journal: JournalAction::MarkFailed,
                },
            ),
            (
                DeferredOutcome {
                    cancelled: false,
                    failed: false,
                    checkpoint_planned: false,
                    checkpoint_ok: false,
                },
                TailAction {
                    reconcile_credential: false,
                    write_done_marker: true,
                    journal: JournalAction::Clear,
                },
            ),
            (
                DeferredOutcome {
                    cancelled: false,
                    failed: false,
                    checkpoint_planned: true,
                    checkpoint_ok: true,
                },
                TailAction {
                    reconcile_credential: true,
                    write_done_marker: true,
                    journal: JournalAction::Clear,
                },
            ),
        ];
        for (outcome, expected) in cases {
            assert_eq!(deferred_tail(outcome), expected);
        }
    }

    #[test]
    fn is_agent_choice_table() {
        let mut cfg = crate::config::Config::default();
        cfg.agents.push(crate::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "__shell__".into(),
            command: "__shell__".into(),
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
        });
        cfg.agents.push(crate::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "codex".into(),
            command: "codex".into(),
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
        });
        assert!(!is_agent_choice(&cfg, "shell"));
        assert!(!is_agent_choice(&cfg, "__shell__"));
        assert!(is_agent_choice(&cfg, "codex"));
        assert!(!is_agent_choice(&cfg, "unknown"));
    }
}
