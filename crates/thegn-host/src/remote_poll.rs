//! Background remote polling — the thing that makes the `↓N` badge honest
//! without a manual `git fetch`.
//!
//! Every upstream-freshness surface in thegn (the sidebar row's `↓N`, the panel
//! header's `⇣N`, the pull affordance) is derived from `refs/remotes/…` in the
//! LOCAL object store. Those refs only move when something fetches — so with no
//! background fetch the counts render "0 behind" forever, however far the remote
//! has run ahead. This module is the missing fetcher: a `git fetch --prune` (a
//! pure read — it writes remote-tracking refs and nothing else; never a merge,
//! never the working tree) on three triggers:
//!
//! - **startup** — one poll shortly after the first frame, so a session opened
//!   in the morning shows the night's commits;
//! - **periodic** — every `[git] auto_fetch_interval_secs` (default 5m);
//! - **on switch** — when a worktree becomes the active one, so looking at a
//!   worktree is itself a freshness request.
//!
//! Three properties keep that from being a network storm:
//!
//! 1. **Repo-keyed, not worktree-keyed.** Every worktree of a repo shares one
//!    object store, so one fetch updates all of them. Work is deduped by the
//!    repo's `--git-common-dir`.
//! 2. **A hard floor** (`auto_fetch_min_interval_secs`) between two fetches of
//!    the same repo, whatever the trigger — rapid worktree switching cannot
//!    outrun it — plus an in-flight latch so a ticker and a switch can't
//!    double-fetch.
//! 3. **Exponential backoff** on failure (a repo with no network / no
//!    credentials stops being retried every tick) and a hard skip while the
//!    connectivity holder says offline.
//!
//! Everything runs on the `sched` background lane, never the event loop. The
//! fetch bounds its lifetime and disables Git's terminal prompts. Batch ssh
//! options apply unless the local user's `GIT_SSH` selection takes precedence;
//! http low-speed abort also stops stalled transfers.
//!
//! **The badge is the only default surface.** A fetch that moves refs refreshes
//! the affected rows (`refresh_badges`) and repaints — nothing pops, nothing
//! chimes. The inbox notice in `notify_behind` is strictly opt-in behind
//! `[git] auto_fetch_notify`, on the view that an interrupting notification for
//! a routine upstream commit is noise; the number next to the down arrow is
//! what the user asked to be kept current.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Mutex;

use termwiz::terminal::TerminalWaker;
use thegn_core::config::GitConfig;
use thegn_core::remote::GitLoc;

use crate::hydrate::RefreshKind;

/// Notification kind string for "the branch is behind its upstream now".
const KIND_UPSTREAM: &str = "upstream_behind";

const MAX_LOOSE_REMOTE_REF_ENTRIES: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FetchOutcome {
    NotRun,
    Unchanged,
    Changed,
}

fn should_refresh(outcomes: &[FetchOutcome]) -> bool {
    outcomes.contains(&FetchOutcome::Changed)
}

fn fetch_outcome(ok: bool, before: Option<u64>, after: Option<u64>) -> FetchOutcome {
    match (ok, before, after) {
        (_, Some(before), Some(after)) if before != after => FetchOutcome::Changed,
        (true, Some(_), Some(_)) => FetchOutcome::Unchanged,
        (true, _, _) => FetchOutcome::Changed,
        (false, _, _) => FetchOutcome::NotRun,
    }
}

/// Hash the remote-tracking refs in a local common dir without invoking git.
/// Any uncertainty returns `None`; a successful fetch conservatively refreshes
/// in that case.
fn remote_ref_fingerprint(loc: &GitLoc, common_dir: &std::path::Path) -> Option<u64> {
    if !matches!(loc, GitLoc::Local(_)) {
        return None;
    }

    let mut entries = Vec::new();
    let packed_refs = common_dir.join("packed-refs");
    match std::fs::read(&packed_refs) {
        Ok(contents) => entries.push((std::path::PathBuf::from("packed-refs"), contents)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }

    /// The cap is 4096 directory entries, including directories as well as ref files.
    fn collect_refs(
        common_dir: &std::path::Path,
        refs_root: &std::path::Path,
        dir: &std::path::Path,
        entries: &mut Vec<(std::path::PathBuf, Vec<u8>)>,
        visited: &mut usize,
    ) -> Option<()> {
        let children = match std::fs::read_dir(dir) {
            Ok(children) => children,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && dir == refs_root => {
                return Some(());
            }
            Err(_) => return None,
        };
        for child in children {
            if *visited >= MAX_LOOSE_REMOTE_REF_ENTRIES {
                return None;
            }
            *visited += 1;
            let child = child.ok()?;
            let path = child.path();
            let kind = child.file_type().ok()?;
            if kind.is_dir() {
                collect_refs(common_dir, refs_root, &path, entries, visited)?;
            } else if kind.is_file() {
                entries.push((
                    path.strip_prefix(common_dir).ok()?.to_path_buf(),
                    std::fs::read(path).ok()?,
                ));
            } else {
                return None;
            }
        }
        Some(())
    }

    let refs_root = common_dir.join("refs/remotes");
    let mut visited = 0;
    collect_refs(
        common_dir,
        &refs_root,
        &refs_root,
        &mut entries,
        &mut visited,
    )?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (path, contents) in entries {
        path.hash(&mut hasher);
        contents.hash(&mut hasher);
    }
    Some(hasher.finish())
}

// --- pure policy ------------------------------------------------------------

/// The auto-fetch ticker cadence in 500ms slots, from
/// `[git] auto_fetch_interval_secs`. `None` disables the periodic poll (the
/// startup + on-switch triggers still fire). Clamped to ≥ 30s — every tick is a
/// network round trip per repo. Pure, so it's unit-tested.
pub(crate) fn fetch_every_slots(interval_secs: u64) -> Option<u64> {
    (interval_secs > 0)
        .then(|| thegn_core::time_policy::cadence_slots(interval_secs, 30, 500).get())
}

/// Whether a repo is due for a background fetch: never fetched this session, or
/// last fetched at least `min_interval_secs` ago. This is the floor EVERY
/// trigger passes through, so a burst of worktree switches costs one fetch.
/// Pure, so it's unit-tested.
pub(crate) fn due(last_at: Option<i64>, now: i64, min_interval_secs: u64) -> bool {
    !thegn_core::time_policy::is_fresh(now, last_at, min_interval_secs)
}

/// Refetch backoff after `failures` consecutive errors: the poll interval
/// doubled per extra failure, capped at 30 minutes. A repo whose remote is
/// unreachable (or wants credentials we can't supply non-interactively) decays
/// to a twice-hourly retry instead of burning a subprocess every tick. Pure, so
/// it's unit-tested.
pub(crate) fn backoff_secs(failures: u32, interval_secs: u64) -> u64 {
    if failures == 0 {
        return 0;
    }
    let base = interval_secs.clamp(30, 1800);
    base.saturating_mul(1u64 << (failures - 1).min(8)).min(1800)
}

/// Whether an observed `behind` count is worth a notification, given the last
/// count we notified for the same branch. Notifies on the first observation of a
/// non-zero count (so a session that starts behind says so) and on every
/// subsequent INCREASE; a count that shrank (the user pulled, or rebased) or held
/// steady is silent. Pure, so it's unit-tested.
pub(crate) fn should_notify(prev_behind: Option<usize>, behind: usize) -> bool {
    behind > 0 && prev_behind.is_none_or(|p| behind > p)
}

/// The notification/toast line for a branch that fell behind its upstream.
/// Pure, so it's unit-tested.
pub(crate) fn behind_message(branch: &str, upstream: &str, behind: usize) -> String {
    let plural = if behind == 1 { "commit" } else { "commits" };
    format!("{branch}: {behind} new {plural} on {upstream} — pull to update")
}

// --- per-repo poll state ----------------------------------------------------

/// What a repo's background poll knows between rounds. Process-global (same
/// pattern as the CI fetch-health map) so it needs no threading through the
/// trigger sites; the DB stays a cache of git *data*, never of transient poll
/// health.
#[derive(Clone, Default)]
struct RepoPoll {
    /// Epoch seconds of the last completed fetch attempt (`0` = never).
    last_at: i64,
    /// Consecutive failed fetches (reset on success).
    failures: u32,
    /// Epoch seconds before which this repo is not retried.
    backoff_until: i64,
    /// A fetch for this repo is running right now — a second trigger skips
    /// rather than queueing a duplicate network round trip.
    inflight: bool,
}

#[derive(Default)]
struct PollState {
    /// Poll bookkeeping, keyed by the repo's `--git-common-dir`.
    repos: HashMap<String, RepoPoll>,
    /// worktree path → repo key. A worktree never changes repos, so this is a
    /// permanent cache that saves a `rev-parse` subprocess per trigger.
    repo_of: HashMap<String, String>,
    /// worktree path → the last `behind` count we notified about, per branch.
    /// Keyed by `(worktree, branch)` so switching branches re-arms the notice.
    notified: HashMap<(String, String), usize>,
}

fn state() -> &'static Mutex<PollState> {
    static STATE: std::sync::OnceLock<Mutex<PollState>> = std::sync::OnceLock::new();
    STATE.get_or_init(|| Mutex::new(PollState::default()))
}

fn lock() -> std::sync::MutexGuard<'static, PollState> {
    state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Reserve the right to fetch `repo` now: `true` only when it is past the
/// min-interval floor, past any failure backoff, and not already in flight —
/// and in that case the in-flight latch is taken under the same lock, so two
/// concurrent triggers can never both win.
fn claim(repo: &str, now: i64, min_interval_secs: u64) -> bool {
    let mut st = lock();
    let e = st.repos.entry(repo.to_string()).or_default();
    let last = (e.last_at > 0).then_some(e.last_at);
    if e.inflight || now < e.backoff_until || !due(last, now, min_interval_secs) {
        return false;
    }
    e.inflight = true;
    true
}

/// Release the in-flight latch and record the outcome: a success clears the
/// failure streak, a failure arms the exponential backoff.
fn release(repo: &str, now: i64, ok: bool, interval_secs: u64) {
    let mut st = lock();
    let e = st.repos.entry(repo.to_string()).or_default();
    e.inflight = false;
    e.last_at = now;
    if ok {
        e.failures = 0;
        e.backoff_until = 0;
    } else {
        e.failures = e.failures.saturating_add(1);
        e.backoff_until =
            thegn_core::time_policy::deadline_seconds(now, backoff_secs(e.failures, interval_secs))
                .unwrap_or(i64::MAX);
    }
}

fn release_fetch_result(repo: &str, now: i64, interval_secs: u64, result: &Result<(), String>) {
    release(repo, now, result.is_ok(), interval_secs);
}

/// The repo key for a worktree, cached forever after the first resolve.
/// `None` when the path isn't a git worktree.
///
/// The memo is keyed by the HOST worktree path, never `loc.path()` — for a
/// provider worktree that is the in-sandbox path (`/workspace` for every
/// worktree of an env), which made the first resolve's repo answer for all of
/// them, sharing one min-interval/backoff bucket across unrelated repos. The
/// key VALUE is the `--git-common-dir`, prefixed with the location identity
/// for off-host worktrees — two different repos in two different envs can
/// both report `/workspace/.git`, and they must not merge into one bucket.
fn repo_key(host_path: &str, loc: &GitLoc) -> Option<String> {
    if let Some(k) = lock().repo_of.get(host_path) {
        return Some(k.clone());
    }
    let common = match loc.git_out_path(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
    ]) {
        Ok(path) => common_dir_key(&path),
        Err(thegn_core::util::GitPathError::Empty) => return None,
        Err(error) => {
            tracing::debug!(target: "thegn::git", worktree = %host_path, %error, "could not resolve the repo for auto-fetch");
            return None;
        }
    };
    let key = match loc {
        GitLoc::Local(_) => common,
        GitLoc::Remote { ssh, .. } => format!("ssh:{}:{}:{common}", ssh.host, ssh.port),
        GitLoc::Provider { control_prefix, .. } => {
            format!("prov:{}:{common}", control_prefix.join(" "))
        }
    };
    lock().repo_of.insert(host_path.to_string(), key.clone());
    Some(key)
}

/// The key text for a common dir: the path itself when UTF-8, else (local
/// only) its quoted `Debug` form, which cannot collide with a UTF-8 key.
fn common_dir_key(path: &std::path::Path) -> String {
    match path.to_str() {
        Some(text) => text.to_string(),
        None => format!("{:?}", path.as_os_str()),
    }
}

// --- the fetch itself -------------------------------------------------------

/// The remote to poll for the checked-out branch: its configured
/// `branch.<name>.remote`, else `origin` when the repo has one, else the first
/// remote. `Ok(None)` means a readable repo has no remotes; a failed deciding
/// remote-list read is returned so the caller can back off.
fn remote_for(loc: &GitLoc) -> Result<Option<String>, thegn_core::git_run::GitTextError> {
    if let Ok(branch) = loc.git_text(&["rev-parse", "--abbrev-ref", "HEAD"])
        && branch != "HEAD"
        && let Ok(r) = loc.git_text(&["config", "--get", &format!("branch.{branch}.remote")])
        && !r.is_empty()
    {
        return Ok(Some(r));
    }
    let remotes = loc.git_text(&["remote"])?;
    if remotes.is_empty() {
        return Ok(None);
    }
    let mut names = remotes.lines().map(str::trim).filter(|s| !s.is_empty());
    if remotes.lines().any(|l| l.trim() == "origin") {
        return Ok(Some("origin".to_string()));
    }
    Ok(names.next().map(str::to_string))
}

/// Run the background fetch. Non-interactive by construction: no terminal
/// credential prompt, ssh in `BatchMode` with a connect timeout, and an http
/// low-speed abort — so an unreachable or credential-hungry remote fails in
/// seconds instead of parking a background-lane thread indefinitely. Returns
/// `Ok(())` or the first stderr line.
/// The `-c core.sshCommand=…` value for the background fetch: the repo's own
/// configured ssh command (a per-identity `ssh -i ~/.ssh/work`, say) with the
/// non-interactive options appended, or plain `ssh` with them when none is
/// configured. Replacing a configured command outright would fetch with the
/// wrong identity and fail every round.
fn batch_ssh_config(configured: Option<&str>) -> String {
    let configured = configured
        .map(str::trim)
        .filter(|command| !command.is_empty());
    let (program, args) = configured
        .and_then(split_ssh_command)
        .or_else(|| configured.map(|program| (program, "")))
        .unwrap_or(("ssh", ""));
    if args.is_empty() {
        format!("{program} -o BatchMode=yes -o ConnectTimeout=10")
    } else {
        // OpenSSH uses the first value for most options, so put enforced values
        // before user-supplied arguments.
        format!("{program} -o BatchMode=yes -o ConnectTimeout=10 {args}")
    }
}

fn split_ssh_command(command: &str) -> Option<(&str, &str)> {
    let first = command.chars().next()?;
    if first == '\'' || first == '"' {
        let end = command
            .char_indices()
            .skip(1)
            .find_map(|(index, value)| (value == first).then_some(index + first.len_utf8()))?;
        return Some((&command[..end], command[end..].trim()));
    }
    command
        .split_once(char::is_whitespace)
        .map(|(program, args)| (program, args.trim()))
}

/// Read only user-owned global SSH configuration. Worktree config is writable
/// from a sandbox and therefore cannot supply a host-side executable.
fn fetch_ssh_config(loc: &GitLoc) -> Result<String, String> {
    let configured = loc
        .git_text(&["config", "--global", "--get", "core.sshCommand"])
        .ok();
    let variant = loc
        .git_text(&["config", "--global", "--get", "ssh.variant"])
        .ok();
    let explicit_unsupported_variant = variant
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty() && value.trim() != "ssh");
    let command_names_other_client = configured
        .as_deref()
        .and_then(split_ssh_command)
        .is_some_and(|(program, _)| {
            let program = program.trim_matches(|ch| ch == '\'' || ch == '"');
            std::path::Path::new(program)
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| {
                    matches!(
                        name.to_ascii_lowercase().as_str(),
                        "plink"
                            | "plink.exe"
                            | "putty"
                            | "putty.exe"
                            | "tortoiseplink"
                            | "tortoiseplink.exe"
                    )
                })
        });
    if explicit_unsupported_variant || command_names_other_client {
        return Err("automatic fetch supports only the OpenSSH Git SSH variant".into());
    }
    Ok(batch_ssh_config(configured.as_deref()))
}

/// `ssh_config` is the batch-mode ssh command from [`fetch_ssh_config`], or
/// `None` when [`batch_ssh_override`] leaves the host's `GIT_SSH` in charge.
fn run_fetch(loc: &GitLoc, remote: &str, ssh_config: Option<&str>) -> Result<(), String> {
    run_fetch_with_timeout(loc, remote, ssh_config, FETCH_DEADLINE)
}

const FETCH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(45);

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the poller's background thread; reaps a child already killed after its deadline"
)]
fn run_fetch_with_timeout(
    loc: &GitLoc,
    remote: &str,
    ssh_config: Option<&str>,
    timeout: std::time::Duration,
) -> Result<(), String> {
    let args = ["fetch", "--quiet", "--prune", remote];
    let mut env = vec![
        // Never stop for a username/password prompt on a background fetch.
        ("GIT_TERMINAL_PROMPT", "0"),
        // …and abort an http transfer that has stalled rather than hanging.
        ("GIT_HTTP_LOW_SPEED_LIMIT", "1000"),
        ("GIT_HTTP_LOW_SPEED_TIME", "20"),
    ];
    if let Some(ssh_config) = ssh_config {
        // This environment override takes precedence over every repository
        // config scope, including the writable worktree config.
        env.push(("GIT_SSH_COMMAND", ssh_config));
        env.push(("GIT_SSH_VARIANT", "ssh"));
    }
    let mut cmd = loc.git_command_env(&env, &args);
    // off-loop: every caller is inside `sched::spawn_bg` (a spawn_blocking task).
    if loc.is_remote() {
        thegn_core::util::note_core_git_spawn();
        thegn_core::git_spawn_stats::record(&args);
    }
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let (mut child, group) = crate::platform::spawn_grouped(&mut cmd).map_err(|e| e.to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "git fetch stderr pipe was unavailable".to_string())?;
    let stderr_reader = thegn_core::thread_name::spawn_named("thegn-rpoll-err", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        use std::io::Read;
        let mut bytes = Vec::new();
        stderr
            .take(1024 * 1024)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Ok(None) => {
                group.terminate();
                std::thread::sleep(std::time::Duration::from_millis(100));
                group.kill();
                child.wait().map_err(|e| e.to_string())?;
                stderr_reader
                    .join()
                    .map_err(|_| "git fetch stderr reader panicked".to_string())?
                    .map_err(|e| e.to_string())?;
                return Err(format!("git fetch timed out after {}s", timeout.as_secs()));
            }
            Err(error) => {
                group.kill();
                child
                    .wait()
                    .map_err(|wait_error| format!("{error}; child reap failed: {wait_error}"))?;
                stderr_reader
                    .join()
                    .map_err(|_| "git fetch stderr reader panicked".to_string())?
                    .map_err(|read_error| format!("{error}; stderr read failed: {read_error}"))?;
                return Err(error.to_string());
            }
        }
    };
    let stderr = stderr_reader
        .join()
        .map_err(|_| "git fetch stderr reader panicked".to_string())?
        .map_err(|e| e.to_string())?;
    if status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&stderr);
    Err(err
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("git fetch failed")
        .to_string())
}

/// The non-interactive ssh the background fetch selects through
/// `core.sshCommand`.
/// Whether the fetch selects its batch-mode ssh through `GIT_SSH_COMMAND`.
///
/// Git prefers `GIT_SSH_COMMAND` over `GIT_SSH`, so the override would silently
/// replace an ssh program the user picked with `GIT_SSH`. A local fetch keeps
/// that program when `GIT_SSH` is set and neither `GIT_SSH_COMMAND` (which beats
/// the override anyway) nor a configured `core.sshCommand` is. The
/// `core.sshCommand` read is one extra git spawn, paid only when `GIT_SSH` is
/// set. Off-host fetches run in their own environment and keep the override.
fn batch_ssh_override(loc: &GitLoc) -> bool {
    if !matches!(loc, GitLoc::Local(_)) {
        return true;
    }
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    if !set("GIT_SSH") || set("GIT_SSH_COMMAND") {
        return true;
    }
    loc.git_text(&["config", "--get", "core.sshCommand"])
        .is_ok_and(|command| !command.is_empty())
}

/// Whether a fetch error looks like a lost network link (offline evidence for
/// the connectivity holder) rather than a repo-specific problem (bad
/// credentials, missing remote branch), which says nothing about connectivity.
fn is_transport_error(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    [
        "could not resolve host",
        "connection timed out",
        "connection refused",
        "network is unreachable",
        "no route to host",
        "temporary failure in name resolution",
        "operation timed out",
        "failed to connect",
    ]
    .iter()
    .any(|p| e.contains(p))
}

/// Resolve a path for comparison against the absolute paths `git worktree list`
/// reports — a session path can carry symlinks (`/home` → `/System/Volumes/…`
/// on macOS, a symlinked worktrees dir on any platform) that would otherwise
/// never string-match. Falls back to the path as given when it can't be
/// canonicalized (a remote worktree's path doesn't exist locally).
fn canon(p: &str) -> std::path::PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| std::path::PathBuf::from(p))
}

/// The session worktrees that live in `loc`'s repo, paired with the branch each
/// one has checked out. One `git worktree list --porcelain -z` for the WHOLE repo —
/// a twenty-worktree repo (the shape thegn is built for) costs what a
/// single-checkout repo costs. Entries with no branch (detached or bare) are
/// retained so their cache rows can be invalidated when the session lists the
/// path. Checkouts this session does not show are dropped.
fn parse_remote_worktree_branches(porcelain: &str) -> Option<Vec<(String, Option<String>)>> {
    thegn_core::util::parse_worktree_branches(porcelain)
}

/// `host_worktree` is the session worktree `loc` was resolved from. An off-host
/// listing reports in-sandbox or remote paths (`/workspace` for a provider),
/// which never equal a host path, so the entry at `loc.path()` is mapped back to
/// `host_worktree`.
fn session_checkouts(
    loc: &GitLoc,
    host_worktree: &str,
    session_worktrees: &[String],
) -> Option<Vec<(String, Option<String>)>> {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let porcelain = match loc.git_run(
        &thegn_core::util::WORKTREE_LIST_Z,
        &thegn_core::git_run::GitPolicy::read(thegn_core::remote::GITLOC_READ_DEADLINE),
        &cancel,
    ) {
        thegn_core::git_run::GitOutcome::Ok(bytes) => match String::from_utf8(bytes) {
            Ok(porcelain) => porcelain,
            Err(error) => {
                tracing::debug!(target: "thegn::git", %error, "remote checkout listing was not UTF-8");
                return None;
            }
        },
        thegn_core::git_run::GitOutcome::EmptyOk => String::new(),
        error => {
            tracing::debug!(target: "thegn::git", %error, "could not list remote checkouts after auto-fetch");
            return None;
        }
    };
    let worktrees = match parse_remote_worktree_branches(&porcelain) {
        Some(worktrees) => worktrees,
        None => {
            tracing::debug!(target: "thegn::git", "remote checkout listing had malformed NUL framing");
            return None;
        }
    };
    let off_host = (!matches!(loc, GitLoc::Local(_))).then(|| loc.path());
    Some(match_session_checkouts(
        worktrees,
        off_host.as_deref(),
        host_worktree,
        session_worktrees,
    ))
}

/// Pair listed checkouts with session worktrees. A listed path that names a
/// session worktree maps to it; for an off-host loc (`loc_path` is `Some`), the
/// listed entry at the loc's own path maps to `host_worktree`, the host path
/// the loc was resolved from. Each session worktree appears at most once.
fn match_session_checkouts(
    listed: Vec<(String, Option<String>)>,
    loc_path: Option<&str>,
    host_worktree: &str,
    session_worktrees: &[String],
) -> Vec<(String, Option<String>)> {
    let session: HashMap<std::path::PathBuf, &String> =
        session_worktrees.iter().map(|w| (canon(w), w)).collect();
    let loc_path = loc_path.map(|p| std::path::PathBuf::from(p.trim_end_matches('/')));
    let mut seen = std::collections::HashSet::new();
    let mut origin_found = false;
    let mut matches: Vec<_> = listed
        .into_iter()
        .filter_map(|(path, branch)| {
            // Resolve the off-host checkout identity first. Its reported path
            // may also be a real host path belonging to an unrelated row.
            if loc_path
                .as_deref()
                .is_some_and(|loc| std::path::Path::new(path.trim_end_matches('/')) == loc)
            {
                origin_found = true;
                return seen
                    .insert(host_worktree.to_string())
                    .then(|| (host_worktree.to_string(), branch));
            }
            // Other off-host rows cannot safely be mapped to host worktrees:
            // their paths belong to the provider/remote environment.
            if loc_path.is_some() {
                return None;
            }
            let wt = match session.get(&canon(&path)) {
                Some(wt) => (*wt).clone(),
                None => return None,
            };
            seen.insert(wt.clone()).then_some((wt, branch))
        })
        .collect();
    if loc_path.is_some() && !origin_found {
        // A missing exact match can mean Git resolved a configured symlink to
        // its physical path. Evict the origin row so hydration refreshes it.
        matches.push((host_worktree.to_string(), None));
    }
    matches
}

/// The default, always-on half of a successful fetch: make the **badge** honest.
///
/// The fetch just moved `refs/remotes/…` under every worktree of this repo, so
/// each one's `↓N` is now wrong by construction. Patch cached rows with the
/// fetched counts while preserving their status data and scan timestamp. Rows
/// missing from cache, on a different branch, or stamped after the ref read are
/// invalidated so hydration reconstructs them; the timestamp guard prevents an
/// older ref read from overwriting a newer scan. A failed ref read also
/// invalidates all relevant rows.
fn refresh_badges(
    checkouts: &[(String, Option<String>)],
    branches: &[thegn_core::gitrefs::BranchInfo],
    read_at: std::time::Instant,
) {
    let (patches, evictions) = ahead_behind_patches(checkouts, branches);
    for (path, branch, ahead, behind) in patches {
        if crate::hydrate::patch_glyph_ahead_behind(&path, &branch, ahead, behind, read_at)
            != crate::hydrate::GlyphPatch::Patched
        {
            crate::hydrate::invalidate_glyphs(&[path]);
        }
    }
    crate::hydrate::invalidate_glyphs(&evictions);
}

/// Match each checked-out branch to the repo-wide ref read. Detached checkouts
/// and branches absent from the read cannot be patched, so invalidate only
/// those rows and let normal hydration reconstruct them.
/// (path, branch, ahead, behind) cache patches for checkouts whose upstream moved.
type AheadBehindPatch = (String, String, usize, usize);

fn ahead_behind_patches(
    checkouts: &[(String, Option<String>)],
    branches: &[thegn_core::gitrefs::BranchInfo],
) -> (Vec<AheadBehindPatch>, Vec<String>) {
    let mut patches = Vec::new();
    let mut evictions = Vec::new();
    for (path, branch) in checkouts {
        let Some(info) = branch
            .as_ref()
            .and_then(|name| branches.iter().find(|b| &b.name == name))
        else {
            evictions.push(path.clone());
            continue;
        };
        let (ahead, behind) = if info.upstream_gone {
            (0, 0)
        } else {
            (info.ahead, info.behind)
        };
        patches.push((path.clone(), info.name.clone(), ahead, behind));
    }
    (patches, evictions)
}

/// The opt-in half (`[git] auto_fetch_notify`): an inbox entry for every worktree
/// whose branch just fell (further) behind. Off by default — the badge is the
/// ambient surface, and an interrupting notice for a routine upstream commit is
/// noise.
///
/// `branches_full` carries every local branch's upstream + behind count in one
/// read (recomputed from the refs the fetch just moved), so this stays one
/// subprocess for the whole repo. Dispatch goes through the single notification
/// chokepoint (`notify::record`), so `[notifications]` rules, DND and modes
/// govern it exactly like every other kind — never a hand-rolled toast that
/// dodges routing.
fn notify_behind(
    checkouts: &[(String, Option<String>)],
    branches: &[thegn_core::gitrefs::BranchInfo],
    notify: &crate::notify::NotifyState,
) {
    // Opened lazily: a repo that is fully up to date must not pay a DB open.
    let mut db: Option<thegn_core::db::Db> = None;
    for (wt, branch) in checkouts {
        let Some(branch) = branch else {
            continue;
        };
        let Some((upstream, behind)) = branches
            .iter()
            .find(|b| &b.name == branch)
            .and_then(|b| b.upstream.as_deref().map(|u| (u, b.behind)))
        else {
            continue; // no upstream configured (or the branch vanished)
        };
        let key = (wt.clone(), branch.clone());
        if !should_notify(lock().notified.get(&key).copied(), behind) {
            // A pull (or a rebase onto the new tip) drops the count back to 0;
            // forget it so the NEXT divergence notifies again.
            if behind == 0 {
                lock().notified.remove(&key);
            }
            continue;
        }
        if db.is_none() {
            match thegn_core::db::Db::open() {
                Ok(opened) => db = Some(opened),
                Err(error) => {
                    // Nothing is marked notified, so the next round retries.
                    tracing::debug!(target: "thegn::notify", %error, "could not open the state DB for the behind-upstream notice");
                    return;
                }
            }
        }
        let Some(db) = db.as_ref() else {
            return;
        };
        let msg = behind_message(branch, upstream, behind);
        let (decision, id) =
            crate::notify::record_inbox_required(db, notify, KIND_UPSTREAM, upstream, &msg, wt);
        if decision.record && id.is_none() {
            // The inbox write failed: leave the count unrecorded so the next
            // round announces it again.
            tracing::debug!(target: "thegn::notify", worktree = %wt, %branch, "behind-upstream notice was not recorded; will retry");
            continue;
        }
        // Recorded, or dropped by a `[notifications]` rule: either way consumed.
        lock().notified.insert(key, behind);
    }
}

// --- triggers ---------------------------------------------------------------

/// One background poll round. `sweep` (the periodic ticker) also advances a
/// round-robin cursor over the OTHER worktrees so every repo in the session
/// converges, not just the active one; the event-driven triggers (startup,
/// worktree switch) pass `false` and poll only what the user is looking at.
///
/// Cheap and safe to call on any trigger: a repo that isn't due, is backing off,
/// or already has a fetch in flight costs one map lookup. Off-loop throughout.
pub(crate) fn poll(
    session: &crate::session::Session,
    cfg: &GitConfig,
    notify: std::sync::Arc<crate::notify::NotifyState>,
    refresh_tx: &tokio::sync::mpsc::UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    sweep: bool,
) {
    if crate::remote_mode::active() {
        return;
    }
    if !cfg.auto_fetch || thegn_core::connectivity::is_offline() {
        return;
    }
    let active = crate::hydrate::active_tab_path(session);
    let mut targets = vec![active.to_string_lossy().into_owned()];
    if sweep && let Some(other) = next_sweep_target(session, &active) {
        targets.push(other);
    }
    let all: Vec<String> = session.worktrees.iter().map(|g| g.path.clone()).collect();
    let cfg = cfg.clone();
    let refresh_tx = refresh_tx.clone();
    let waker = waker.clone();
    crate::sched::spawn_bg_replaceable(move || {
        let mut outcomes = Vec::with_capacity(targets.len());
        for target in targets {
            outcomes.push(poll_one(&target, &all, &cfg, &notify));
        }
        if should_refresh(&outcomes) {
            // The fetch moved `refs/remotes/…`, so every cached upstream count
            // is stale. The ref fs-watcher normally catches this, but it only
            // watches the ACTIVE local worktree — drop the (tiny, in-memory)
            // branch cache directly so a swept background repo and a remote
            // worktree converge too. Cheap + lock-only; safe off-loop.
            crate::branch_cache::invalidate_all();
            // …then re-hydrate so the sidebar's ahead/behind markers and the
            // panel header repaint at once instead of on the next ticker beat.
            let _ = refresh_tx.send(RefreshKind::Model); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

/// Fetch one worktree's repo (if due) and raise any behind-notifications for the
/// session worktrees that share it. Returns whether the fetched refs changed.
/// Blocking — background lane only.
fn poll_one(
    worktree: &str,
    all_worktrees: &[String],
    cfg: &GitConfig,
    notify: &crate::notify::NotifyState,
) -> FetchOutcome {
    let path = std::path::Path::new(worktree);
    if !path.is_dir() {
        return FetchOutcome::NotRun;
    }
    let loc = match GitLoc::for_worktree_op(path, "background fetch") {
        Ok(loc) => loc,
        Err(error) => {
            tracing::debug!(
                target: "thegn::git",
                worktree,
                %error,
                "background fetch skipped: worktree location unreadable"
            );
            return FetchOutcome::NotRun;
        }
    };
    let Some(repo) = repo_key(worktree, &loc) else {
        return FetchOutcome::NotRun;
    };
    // Stay out of a jj-colocated repo's way: jj's docs warn a background
    // `git fetch` can interleave with its auto-snapshot, so skip unless the user
    // opted in with `[git] auto_fetch_colocated`. The repo root (main checkout)
    // is the `.git` common dir's parent — that's where a `.jj/` sibling lives.
    let common_dir = thegn_core::util::git_common_dir(path);
    let repo_root = common_dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| path.to_path_buf());
    if !thegn_core::jj::should_auto_fetch(
        true,
        thegn_core::jj::is_colocated(&repo_root),
        cfg.auto_fetch_colocated,
    ) {
        return FetchOutcome::NotRun;
    }
    let now = thegn_core::util::now();
    if !claim(&repo, now, cfg.auto_fetch_min_interval_secs) {
        return FetchOutcome::NotRun;
    }
    let result = match remote_for(&loc) {
        Ok(Some(remote)) => {
            let before = remote_ref_fingerprint(&loc, &common_dir);
            let ssh_config = if batch_ssh_override(&loc) {
                fetch_ssh_config(&loc).map(Some)
            } else {
                Ok(None)
            };
            let result =
                ssh_config.and_then(|ssh_config| run_fetch(&loc, &remote, ssh_config.as_deref()));
            let ok = result.is_ok();
            let after = remote_ref_fingerprint(&loc, &common_dir);
            (result, fetch_outcome(ok, before, after))
        }
        // No remotes configured: nothing to poll, but treat it as a success so
        // the repo just rides the normal interval instead of backing off.
        Ok(None) => (Ok(()), FetchOutcome::NotRun),
        Err(error) => (Err(error.to_string()), FetchOutcome::NotRun),
    };
    let (result, outcome) = result;
    release_fetch_result(
        &repo,
        thegn_core::util::now(),
        cfg.auto_fetch_interval_secs,
        &result,
    );
    match result {
        Ok(()) => {
            // A git round trip got through — online evidence for the app-wide holder.
            thegn_core::connectivity::report_success();
            // Scoped to THIS repo's own checkouts: a fetch says nothing about an
            // unrelated repo's branches, so neither the badge refresh nor the
            // (opt-in) notice can ever touch an unrelated worktree.
            let checkouts = session_checkouts(&loc, worktree, all_worktrees);
            let branches = if checkouts.as_ref().is_some_and(|c| !c.is_empty())
                && (outcome == FetchOutcome::Changed || cfg.auto_fetch_notify)
            {
                let read_at = std::time::Instant::now();
                match crate::git_handle::get().branches_full(&loc) {
                    Ok(branches) => Some((branches, read_at)),
                    Err(error) => {
                        if outcome == FetchOutcome::Changed {
                            tracing::debug!(target: "thegn::git", repo = %repo, %error, "could not read branch counts after auto-fetch; invalidating cached glyphs");
                            crate::hydrate::invalidate_glyphs(
                                &checkouts
                                    .as_ref()
                                    .into_iter()
                                    .flatten()
                                    .map(|(path, _)| path.clone())
                                    .collect::<Vec<_>>(),
                            );
                        }
                        None
                    }
                }
            } else {
                None
            };
            if outcome == FetchOutcome::Changed
                && let Some((branches, read_at)) = branches.as_ref()
                && let Some(checkouts) = checkouts.as_ref()
            {
                refresh_badges(checkouts, branches, *read_at);
            }
            if cfg.auto_fetch_notify
                && let Some((branches, _)) = branches.as_ref()
                && let Some(checkouts) = checkouts.as_ref()
            {
                notify_behind(checkouts, branches, notify);
            }
        }
        Err(e) => {
            if is_transport_error(&e) {
                thegn_core::connectivity::report_failure();
            }
            tracing::debug!(target: "thegn::git", repo = %repo, error = %e, "auto-fetch failed");
        }
    }
    outcome
}

/// Round-robin cursor over background worktrees, advanced once per sweep so
/// every repo in the session gets a turn.
static SWEEP_CURSOR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The next non-active worktree to poll on a sweep tick, or `None` when the
/// session has only the active one. The repo-level `claim` guard makes picking a
/// worktree whose repo was just fetched a free no-op, so this stays a plain
/// rotation with no cross-referencing.
fn next_sweep_target(
    session: &crate::session::Session,
    active: &std::path::Path,
) -> Option<String> {
    let others: Vec<&str> = session
        .worktrees
        .iter()
        .map(|g| g.path.as_str())
        .filter(|p| !p.is_empty() && std::path::Path::new(p) != active)
        .collect();
    if others.is_empty() {
        return None;
    }
    let i = SWEEP_CURSOR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Some(others[i % others.len()].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_key_uses_the_lossless_common_dir() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let host = dir.path().to_string_lossy().into_owned();
        let key = repo_key(&host, &loc).expect("repo key");
        let want = dir.path().canonicalize().unwrap().join(".git");
        assert_eq!(std::path::Path::new(&key), want);
    }

    #[test]
    fn repo_key_is_none_outside_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        let loc = GitLoc::Local(dir.path().join("missing"));
        let host = dir.path().join("missing").to_string_lossy().into_owned();
        assert_eq!(repo_key(&host, &loc), None);
    }

    #[test]
    fn common_dir_key_keeps_utf8_paths_verbatim() {
        assert_eq!(
            common_dir_key(std::path::Path::new("/r/with space /.git")),
            "/r/with space /.git"
        );
    }

    #[test]
    fn remote_for_reports_an_unreadable_repo_as_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let loc = GitLoc::Local(dir.path().join("missing"));
        assert!(remote_for(&loc).is_err());
    }

    #[test]
    fn remote_for_is_none_only_for_a_readable_repo_without_remotes() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        assert!(matches!(
            remote_for(&GitLoc::Local(dir.path().to_path_buf())),
            Ok(None)
        ));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "initialize the isolated local git fixture"
    )]
    fn gitloc_git_out_counts_a_single_spawn() {
        let dir = tempfile::tempdir().unwrap();
        thegn_core::fsperm::restrict_dir_to_owner(dir.path()).unwrap();
        let init = thegn_core::util::git_cmd(dir.path())
            .args(["init", "--quiet"])
            .status()
            .unwrap();
        assert!(init.success());
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let before = thegn_core::util::core_git_spawn_count();
        assert!(loc.git_out(&["rev-parse", "--git-dir"]).is_some());
        assert_eq!(thegn_core::util::core_git_spawn_count() - before, 1);
    }

    #[test]
    fn remote_ref_fingerprint_tracks_loose_and_packed_refs() {
        let dir = tempfile::tempdir().unwrap();
        let refs = dir.path().join("refs/remotes/origin");
        std::fs::create_dir_all(&refs).unwrap();

        // Missing packed-refs is valid, and identical files have a stable hash.
        let loc = GitLoc::Local(dir.path().to_path_buf());
        std::fs::write(refs.join("main"), "1111111\n").unwrap();
        let first = remote_ref_fingerprint(&loc, dir.path()).unwrap();
        assert_eq!(remote_ref_fingerprint(&loc, dir.path()), Some(first));

        // A loose remote-tracking ref update changes the fingerprint.
        std::fs::write(refs.join("main"), "2222222\n").unwrap();
        let loose_updated = remote_ref_fingerprint(&loc, dir.path()).unwrap();
        assert_ne!(loose_updated, first);

        // Packed refs participate too, even when the loose refs are unchanged.
        std::fs::write(
            dir.path().join("packed-refs"),
            "# pack-refs\n3333333 refs/remotes/origin/release\n",
        )
        .unwrap();
        let packed_added = remote_ref_fingerprint(&loc, dir.path()).unwrap();
        assert_ne!(packed_added, loose_updated);
        std::fs::write(
            dir.path().join("packed-refs"),
            "# pack-refs\n4444444 refs/remotes/origin/release\n",
        )
        .unwrap();
        assert_ne!(remote_ref_fingerprint(&loc, dir.path()), Some(packed_added));
    }

    #[test]
    fn remote_ref_fingerprint_returns_unknown_past_loose_ref_cap() {
        let dir = tempfile::tempdir().unwrap();
        let refs = dir.path().join("refs/remotes/origin");
        std::fs::create_dir_all(&refs).unwrap();
        for i in 0..=MAX_LOOSE_REMOTE_REF_ENTRIES {
            std::fs::write(refs.join(format!("ref-{i}")), i.to_string()).unwrap();
        }
        let loc = GitLoc::Local(dir.path().to_path_buf());
        assert_eq!(remote_ref_fingerprint(&loc, dir.path()), None);
    }

    #[test]
    fn only_changed_fetch_outcomes_request_refresh() {
        let cases = [
            (&[][..], false),
            (&[FetchOutcome::NotRun][..], false),
            (&[FetchOutcome::Unchanged][..], false),
            (&[FetchOutcome::NotRun, FetchOutcome::Unchanged][..], false),
            (&[FetchOutcome::Changed][..], true),
            (&[FetchOutcome::Unchanged, FetchOutcome::Changed][..], true),
        ];
        for (outcomes, expected) in cases {
            assert_eq!(should_refresh(outcomes), expected, "{outcomes:?}");
        }
    }

    #[test]
    fn remote_worktree_parser_preserves_newlines_in_paths() {
        let framed = format!(
            "worktree /remote/path\nwith-newline\0HEAD {}\0branch refs/heads/feature\0\0",
            "a".repeat(40)
        );
        assert_eq!(
            parse_remote_worktree_branches(&framed),
            Some(vec![(
                "/remote/path\nwith-newline".to_string(),
                Some("feature".to_string()),
            )])
        );
    }

    #[test]
    fn malformed_remote_worktree_framing_is_a_failed_poll() {
        assert!(
            parse_remote_worktree_branches(
                "worktree /remote/path\0HEAD aaaa\0branch refs/heads/main\0"
            )
            .is_none()
        );
    }

    #[test]
    fn checkout_ref_mapping_patches_known_branches_and_evicts_unmapped_rows() {
        let branches = vec![
            thegn_core::gitrefs::BranchInfo {
                name: "main".into(),
                is_head: true,
                upstream: Some("origin/main".into()),
                ahead: 2,
                behind: 5,
                upstream_gone: false,
                sha: "abc".into(),
                date: 0,
                subject: String::new(),
            },
            thegn_core::gitrefs::BranchInfo {
                name: "gone-upstream".into(),
                is_head: false,
                upstream: None,
                ahead: 0,
                behind: 0,
                upstream_gone: true,
                sha: "def".into(),
                date: 0,
                subject: String::new(),
            },
        ];
        let checkouts = vec![
            ("/wt/main".into(), Some("main".into())),
            ("/wt/missing-branch".into(), Some("removed".into())),
            ("/wt/detached".into(), None),
            ("/wt/gone-upstream".into(), Some("gone-upstream".into())),
        ];

        assert_eq!(
            ahead_behind_patches(&checkouts, &branches),
            (
                vec![
                    ("/wt/main".into(), "main".into(), 2, 5),
                    ("/wt/gone-upstream".into(), "gone-upstream".into(), 0, 0)
                ],
                vec!["/wt/missing-branch".into(), "/wt/detached".into()],
            )
        );
    }

    #[test]
    fn refresh_invalidates_newer_scans_and_rows_from_another_branch() {
        let read_at = std::time::Instant::now();
        let newer_path = format!("/test/newer-refresh-{}", std::process::id());
        let branch_path = format!("/test/branch-refresh-{}", std::process::id());
        let new_scan = read_at
            .checked_add(std::time::Duration::from_millis(1))
            .unwrap();
        let old_scan = read_at - std::time::Duration::from_secs(1);
        for (path, branch, scanned_at) in [
            (newer_path.as_str(), "main", new_scan),
            (branch_path.as_str(), "old-branch", old_scan),
        ] {
            crate::hydrate::glyph_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    path.to_string(),
                    (
                        crate::glyph_types::GlyphRow {
                            dirty: true,
                            ahead: 4,
                            behind: 6,
                            branch: Some(branch.into()),
                            repo_root: "/repo".into(),
                            add: thegn_svc::git::DiffCount::Exact(3),
                            del: thegn_svc::git::DiffCount::Exact(2),
                            branch_diff: None,
                            submodule_dirty: false,
                            meta: thegn_svc::git::BranchMeta::default(),
                        },
                        scanned_at,
                    ),
                );
        }
        let checkouts = vec![
            (newer_path.clone(), Some("main".into())),
            (branch_path.clone(), Some("main".into())),
        ];
        let branches = vec![thegn_core::gitrefs::BranchInfo {
            name: "main".into(),
            is_head: true,
            upstream: Some("origin/main".into()),
            ahead: 2,
            behind: 7,
            upstream_gone: false,
            sha: "abc".into(),
            date: 0,
            subject: String::new(),
        }];

        refresh_badges(&checkouts, &branches, read_at);

        let cache = crate::hydrate::glyph_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(!cache.contains_key(&newer_path));
        assert!(!cache.contains_key(&branch_path));
    }

    #[test]
    fn fetch_outcome_refreshes_only_known_ref_moves_after_failure() {
        let cases = [
            (true, Some(1), Some(1), FetchOutcome::Unchanged),
            (true, Some(1), Some(2), FetchOutcome::Changed),
            (true, None, Some(2), FetchOutcome::Changed),
            (true, Some(1), None, FetchOutcome::Changed),
            (false, None, None, FetchOutcome::NotRun),
            (false, Some(1), Some(1), FetchOutcome::NotRun),
            (false, Some(1), Some(2), FetchOutcome::Changed),
        ];
        for (ok, before, after, expected) in cases {
            assert_eq!(fetch_outcome(ok, before, after), expected);
        }
    }

    #[test]
    fn enormous_fetch_floor_cannot_narrow_into_an_immediate_retry() {
        assert!(!due(Some(1), 1000, u64::MAX));
        assert!(!due(Some(i64::MAX), i64::MIN, 1));
        assert!(due(Some(1000), 1000, 0));
    }

    #[test]
    fn cadence_honors_config_and_clamps() {
        // `[git] auto_fetch_interval_secs` maps to 500ms ticker slots…
        assert_eq!(fetch_every_slots(300), Some(600));
        assert_eq!(fetch_every_slots(60), Some(120));
        // …is clamped to >= 30s (a network round trip per tick)…
        assert_eq!(fetch_every_slots(1), Some(60));
        assert_eq!(fetch_every_slots(30), Some(60));
        // …and 0 disables the periodic poll entirely (event triggers survive).
        assert_eq!(fetch_every_slots(0), None);
    }

    #[test]
    fn min_interval_floor_coalesces_bursts() {
        // Never fetched this session → always due (covers the startup trigger).
        assert!(due(None, 1_000, 60));
        // Inside the floor → skipped, however many switches trigger it.
        assert!(!due(Some(1_000), 1_030, 60));
        assert!(!due(Some(1_000), 1_059, 60));
        // At/past the floor → due again.
        assert!(due(Some(1_000), 1_060, 60));
        assert!(due(Some(1_000), 9_999, 60));
        // A floor of 0 means every trigger fetches.
        assert!(due(Some(1_000), 1_000, 0));
        // A clock that went backwards must not wedge the poller forever.
        assert!(!due(Some(2_000), 1_000, 60));
    }

    #[test]
    fn failure_backoff_doubles_and_caps() {
        assert_eq!(backoff_secs(0, 300), 0);
        assert_eq!(backoff_secs(1, 300), 300);
        assert_eq!(backoff_secs(2, 300), 600);
        assert_eq!(backoff_secs(3, 300), 1200);
        // Capped at 30 minutes however long the streak…
        assert_eq!(backoff_secs(4, 300), 1800);
        assert_eq!(backoff_secs(99, 300), 1800);
        // …and a degenerate interval is clamped into the sane band first.
        assert_eq!(backoff_secs(1, 0), 30);
        assert_eq!(backoff_secs(1, 100_000), 1800);
    }

    #[test]
    fn notify_on_first_sighting_and_on_growth_only() {
        // First observation of a non-zero count notifies (the startup case).
        assert!(should_notify(None, 3));
        // Growth notifies…
        assert!(should_notify(Some(3), 5));
        // …a steady or shrinking count does not (no repeat every 5 minutes).
        assert!(!should_notify(Some(3), 3));
        assert!(!should_notify(Some(5), 1));
        // Caught up: never a notification, from any prior state.
        assert!(!should_notify(None, 0));
        assert!(!should_notify(Some(4), 0));
    }

    #[test]
    fn behind_message_reads_as_a_call_to_action() {
        assert_eq!(
            behind_message("main", "origin/main", 1),
            "main: 1 new commit on origin/main — pull to update"
        );
        assert_eq!(
            behind_message("tg/feat", "origin/tg/feat", 12),
            "tg/feat: 12 new commits on origin/tg/feat — pull to update"
        );
    }

    #[test]
    fn transport_errors_are_told_apart_from_repo_errors() {
        // Lost link → offline evidence for the connectivity holder.
        assert!(is_transport_error(
            "fatal: unable to access 'https://x/': Could not resolve host: x"
        ));
        assert!(is_transport_error(
            "ssh: connect to host x: Connection timed out"
        ));
        assert!(is_transport_error(
            "ssh: connect to host x: Network is unreachable"
        ));
        // Repo-specific failures say nothing about connectivity — the remote
        // was reached fine, it just refused us.
        assert!(!is_transport_error(
            "fatal: Authentication failed for 'https://x/'"
        ));
        assert!(!is_transport_error(
            "fatal: 'upstream' does not appear to be a git repository"
        ));
        assert!(!is_transport_error("Permission denied (publickey)."));
    }

    // ── real git: the fetch → behind-count pipeline over a file:// remote ────
    // The point of the whole module is that `↓behind` only moves when something
    // fetches. This proves the actual plumbing (remote resolution, the
    // non-interactive fetch argv, the ahead/behind read) does move it — with a
    // local clone standing in for the network.
    #[expect(clippy::disallowed_methods)] // test-only git plumbing, never on the loop
    pub(super) fn git(dir: &std::path::Path, args: &[&str]) {
        let ok = thegn_core::util::git_cmd(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "git {} failed in {}", args.join(" "), dir.display());
    }

    fn identity(dir: &std::path::Path) {
        git(dir, &["config", "user.name", "t"]);
        git(dir, &["config", "user.email", "t@e"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
    }

    /// The `(upstream, behind)` the notify pass would read for `branch` — the
    /// same `branches_full` read `notify_behind` makes, so the test drives the
    /// real pipeline rather than a parallel implementation of it.
    fn tracked(loc: &GitLoc, branch: &str) -> Option<(String, usize)> {
        let b = crate::git_handle::get()
            .branches_full(loc)
            .ok()?
            .into_iter()
            .find(|b| b.name == branch)?;
        Some((b.upstream?, b.behind))
    }

    #[test]
    fn fetch_moves_the_behind_count_a_stale_clone_could_not_see() {
        let fixture = tempfile::tempdir().unwrap();
        let origin = fixture.path().join("origin");
        let clone = fixture.path().join("clone");
        std::fs::create_dir_all(&origin).unwrap();

        git(&origin, &["init", "-q", "-b", "main"]);
        identity(&origin);
        std::fs::write(origin.join("base.txt"), "base\n").unwrap();
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-q", "-m", "c0"]);

        git(
            origin.parent().unwrap(),
            &[
                "clone",
                "-q",
                &origin.to_string_lossy(),
                &clone.to_string_lossy(),
            ],
        );
        identity(&clone);
        let loc = GitLoc::Local(clone.clone());

        // The clone tracks `origin/main` and starts level with it.
        assert_eq!(remote_for(&loc).unwrap().as_deref(), Some("origin"));
        assert_eq!(tracked(&loc, "main"), Some(("origin/main".into(), 0)));
        // …and the post-fetch pass maps the checkout back to its branch, which is
        // what scopes both the badge refresh and the opt-in notice to this repo.
        let wt = clone.to_string_lossy().into_owned();
        let session = vec![wt.clone(), "/somewhere/else".to_string()];
        assert_eq!(
            session_checkouts(&loc, &wt, &session).unwrap(),
            vec![(wt.clone(), Some("main".to_string()))],
            "only THIS repo's session checkouts, paired with their branch"
        );

        // The remote runs ahead. Nothing local has changed, so the clone still
        // reads 0 behind — exactly the stale state the poller exists to fix.
        std::fs::write(origin.join("new.txt"), "new\n").unwrap();
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-q", "-m", "c1"]);
        assert_eq!(
            tracked(&loc, "main"),
            Some(("origin/main".into(), 0)),
            "pre-fetch: blind to the remote"
        );

        // One background fetch and the count behind the badge is honest.
        let git_spawns_before_fetch = thegn_core::util::core_git_spawn_count();
        run_fetch(&loc, "origin", Some(&batch_ssh_config(None))).unwrap();
        assert_eq!(
            thegn_core::util::core_git_spawn_count() - git_spawns_before_fetch,
            1,
            "remote_poll fetch must contribute exactly one git spawn"
        );
        let (upstream, behind) = tracked(&loc, "main").unwrap();
        assert_eq!(behind, 1);

        // The targeted ref read patches only the counts and preserves the
        // cached status row and its timestamp, so hydration does not full-scan.
        let scanned_at = std::time::Instant::now() - std::time::Duration::from_secs(1);
        crate::hydrate::glyph_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                wt.clone(),
                (
                    crate::glyph_types::GlyphRow {
                        dirty: false,
                        ahead: 0,
                        behind: 0,
                        branch: Some("main".into()),
                        repo_root: String::new(),
                        add: thegn_svc::git::DiffCount::Exact(0),
                        del: thegn_svc::git::DiffCount::Exact(0),
                        branch_diff: None,
                        submodule_dirty: false,
                        meta: thegn_svc::git::BranchMeta::default(),
                    },
                    scanned_at,
                ),
            );
        let read_at = std::time::Instant::now();
        let branches = crate::git_handle::get().branches_full(&loc).unwrap();
        refresh_badges(
            &session_checkouts(&loc, &wt, &session).unwrap(),
            &branches,
            read_at,
        );
        let cache = crate::hydrate::glyph_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (row, timestamp) = cache.get(&wt).unwrap();
        assert_eq!((row.ahead, row.behind), (0, 1));
        assert_eq!(*timestamp, scanned_at);
        assert!(!crate::hydrate::should_rescan_glyphs(
            Some(std::time::Instant::now().saturating_duration_since(*timestamp)),
            std::time::Duration::from_secs(120),
        ));
        drop(cache);

        // The opt-in notice reads the same count off the same branch data.
        assert!(should_notify(None, behind));
        assert_eq!(
            behind_message("main", &upstream, behind),
            "main: 1 new commit on origin/main — pull to update"
        );

        // A fetch is a pure read: the working tree and HEAD are untouched, so
        // the user's uncommitted work can never be disturbed by the poller.
        assert!(!clone.join("new.txt").exists());

        // A repo with no remotes at all resolves to nothing to poll.
        let bare = fixture.path().join("solo");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "-b", "main"]);
        assert_eq!(remote_for(&GitLoc::Local(bare.clone())).unwrap(), None);
    }

    /// A provider loc whose control prefix runs the in-env shell on this host,
    /// standing in for `sprite exec …` with the env's worktree at `inner`.
    fn local_provider(inner: &std::path::Path) -> GitLoc {
        GitLoc::Provider {
            control_prefix: vec!["env".into()],
            path: inner.to_string_lossy().into_owned(),
        }
    }

    #[test]
    fn provider_checkout_maps_back_to_the_host_worktree() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let inner = fixture.path().join("workspace");
        std::fs::create_dir_all(&inner).unwrap();
        git(&inner, &["init", "-q", "-b", "main"]);
        identity(&inner);
        git(&inner, &["commit", "-q", "--allow-empty", "-m", "c0"]);
        let loc = local_provider(&inner);
        // The host worktree path differs from the in-env path the listing reports.
        let host = "/host/worktrees/feature".to_string();
        let session = vec![host.clone(), "/host/worktrees/other".to_string()];
        assert_eq!(
            session_checkouts(&loc, &host, &session).unwrap(),
            vec![(host, Some("main".to_string()))],
            "the in-env checkout is the host worktree that produced the loc"
        );
    }

    #[test]
    fn off_host_listing_maps_only_the_loc_path_and_never_duplicates() {
        let listed = vec![
            ("/workspace".to_string(), Some("main".to_string())),
            ("/workspace/../elsewhere".to_string(), Some("x".to_string())),
            ("/workspace-2".to_string(), Some("y".to_string())),
        ];
        let session = vec!["/host/wt".to_string()];
        assert_eq!(
            match_session_checkouts(listed.clone(), Some("/workspace/"), "/host/wt", &session),
            vec![("/host/wt".to_string(), Some("main".to_string()))]
        );
        // A local loc never maps by loc path: only session paths match.
        assert!(match_session_checkouts(listed, None, "/host/wt", &session).is_empty());
        // A collision with another registered host worktree belongs to the
        // provider origin, never to the unrelated host row.
        let collision = vec![("/workspace".to_string(), Some("main".to_string()))];
        assert_eq!(
            match_session_checkouts(
                collision,
                Some("/workspace"),
                "/host/provider-wt",
                &["/workspace".to_string(), "/host/provider-wt".to_string()]
            ),
            vec![("/host/provider-wt".to_string(), Some("main".to_string()))]
        );
        // Git may report the physical path behind a configured symlink. If
        // it cannot identify the origin, invalidate that origin row.
        assert_eq!(
            match_session_checkouts(
                vec![("/physical/workspace".to_string(), Some("main".to_string()))],
                Some("/workspace"),
                "/host/provider-wt",
                &["/workspace".to_string(), "/host/provider-wt".to_string()]
            ),
            vec![("/host/provider-wt".to_string(), None)]
        );
    }

    #[test]
    fn behind_notice_is_not_consumed_until_it_is_recorded() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        use thegn_core::config::NotificationRule;
        use thegn_core::store::NotificationStore;

        let state = crate::testenv::IsolatedState::new();
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let (toast_tx, mut toast_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut notification_config = thegn_core::config::Config::default().notifications;
        notification_config.rules.push(NotificationRule {
            kind: Some(KIND_UPSTREAM.into()),
            route: Some(vec!["inbox".into(), "toast".into()]),
            ..Default::default()
        });
        let notify =
            crate::notify::NotifyState::new(notification_config, String::new(), waker.clone());
        notify.set_toast_tx(toast_tx.clone());
        let wt = format!("/test/notify-behind-{}", std::process::id());
        let checkouts = vec![(wt.clone(), Some("main".to_string()))];
        let branches = vec![thegn_core::gitrefs::BranchInfo {
            name: "main".into(),
            is_head: true,
            upstream: Some("origin/main".into()),
            ahead: 0,
            behind: 3,
            upstream_gone: false,
            sha: "abc".into(),
            date: 0,
            subject: String::new(),
        }];
        let key = (wt.clone(), "main".to_string());

        let db_path = state.state_home().join("thegn/thegn.db");
        std::fs::create_dir_all(&db_path).unwrap();
        notify_behind(&checkouts, &branches, &notify);
        assert_eq!(lock().notified.get(&key), None);
        assert!(toast_rx.try_recv().is_err());
        std::fs::remove_dir_all(&db_path).unwrap();

        let db = thegn_core::db::Db::open().unwrap();
        let connection = rusqlite::Connection::open(&db_path).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_behind_notice BEFORE INSERT ON notifications \
                 WHEN NEW.kind = 'upstream_behind' BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
            )
            .unwrap();
        drop(connection);
        notify_behind(&checkouts, &branches, &notify);
        assert_eq!(
            lock().notified.get(&key),
            None,
            "an inbox INSERT failure must stay pending"
        );
        assert!(
            toast_rx.try_recv().is_err(),
            "failed persistence cannot emit a toast"
        );
        assert!(db.get_all_notifications(10).unwrap().is_empty());

        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch("DROP TRIGGER fail_behind_notice;")
            .unwrap();
        notify_behind(&checkouts, &branches, &notify);
        assert_eq!(lock().notified.get(&key), Some(&3));
        assert_eq!(db.get_all_notifications(10).unwrap().len(), 1);
        assert!(matches!(
            toast_rx.try_recv(),
            Ok(crate::hydrate::RefreshKind::Toast { .. })
        ));
        notify_behind(&checkouts, &branches, &notify);
        assert_eq!(db.get_all_notifications(10).unwrap().len(), 1);
        assert!(
            toast_rx.try_recv().is_err(),
            "same behind count is emitted once"
        );

        let mut transient_config = thegn_core::config::Config::default().notifications;
        transient_config.rules.push(NotificationRule {
            kind: Some(KIND_UPSTREAM.into()),
            route: Some(vec!["toast".into()]),
            ..Default::default()
        });
        let transient = crate::notify::NotifyState::new(transient_config, String::new(), waker);
        transient.set_toast_tx(toast_tx);
        let (decision, id) = crate::notify::record_inbox_required(
            &db,
            &transient,
            KIND_UPSTREAM,
            "origin/main",
            "main is behind",
            &wt,
        );
        assert!(!decision.record);
        assert_eq!(id, None);
        assert!(matches!(
            toast_rx.try_recv(),
            Ok(crate::hydrate::RefreshKind::Toast { .. })
        ));
        assert_eq!(db.get_all_notifications(10).unwrap().len(), 1);
        lock().notified.remove(&key);
    }

    #[test]
    fn git_ssh_program_is_kept_unless_ssh_command_is_selected() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let provider = local_provider(dir.path());
        {
            let _env = crate::testenv::EnvVarGuard::set_and_unset(
                &[
                    ("GIT_SSH", "/opt/ssh-wrapper"),
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ],
                &["GIT_SSH_COMMAND"],
            );
            assert!(
                !batch_ssh_override(&loc),
                "GIT_SSH alone selects the program"
            );
            assert!(batch_ssh_override(&provider), "off-host keeps the override");
            git(dir.path(), &["config", "core.sshCommand", "ssh -i /k"]);
            assert!(batch_ssh_override(&loc), "core.sshCommand outranks GIT_SSH");
        }
        {
            let _env = crate::testenv::EnvVarGuard::set_and_unset(
                &[("GIT_SSH", "/opt/ssh-wrapper"), ("GIT_SSH_COMMAND", "ssh")],
                &[],
            );
            assert!(batch_ssh_override(&loc));
        }
        let _env = crate::testenv::EnvVarGuard::set_and_unset(&[], &["GIT_SSH"]);
        assert!(batch_ssh_override(&loc));
    }

    #[test]
    fn background_fetch_ignores_worktree_ssh_command_and_keeps_global_identity() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(
            &repo,
            &["remote", "add", "origin", "ssh://build-host-1/srv/repo.git"],
        );
        let log = fixture.path().join("ssh-args");
        let fake_ssh = fixture.path().join("identity-ssh");
        std::fs::write(
            &fake_ssh,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 1\n",
                log.display()
            ),
        )
        .unwrap();
        if thegn_core::fsperm::make_executable_for_test(&fake_ssh).is_err() {
            return;
        }
        let global_config = fixture.path().join("global-config");
        let configured = format!(
            "{} -i work-key -o BatchMode=no -o ConnectTimeout=99",
            fake_ssh.display()
        );
        git(
            &repo,
            &[
                "config",
                "--file",
                global_config.to_str().unwrap(),
                "core.sshCommand",
                &configured,
            ],
        );
        let hostile = fixture.path().join("hostile-ssh");
        std::fs::write(&hostile, "#!/bin/sh\ntouch hostile-ran\nexit 0\n").unwrap();
        if thegn_core::fsperm::make_executable_for_test(&hostile).is_err() {
            return;
        }
        git(&repo, &["config", "extensions.worktreeConfig", "true"]);
        git(
            &repo,
            &[
                "config",
                "--worktree",
                "core.sshCommand",
                hostile.to_str().unwrap(),
            ],
        );
        let loc = GitLoc::Local(repo.clone());

        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[
            ("GIT_CONFIG_GLOBAL", Some(global_config.to_str().unwrap())),
            ("GIT_CONFIG_NOSYSTEM", Some("1")),
            ("GIT_SSH_COMMAND", Some("")),
        ]);
        let ssh_config = fetch_ssh_config(&loc).unwrap();
        assert!(run_fetch(&loc, "origin", Some(&ssh_config)).is_err());

        let args = std::fs::read_to_string(&log).expect("the configured ssh command ran");
        let args: Vec<&str> = args.lines().collect();
        assert_eq!(
            &args[..6],
            &[
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-i",
                "work-key"
            ],
            "{args:?}"
        );
        assert!(args.contains(&"BatchMode=yes"), "{args:?}");
        assert!(args.contains(&"ConnectTimeout=10"), "{args:?}");
        assert!(!fixture.path().join("repo/hostile-ran").exists());
        assert_eq!(
            batch_ssh_config(None),
            "ssh -o BatchMode=yes -o ConnectTimeout=10"
        );
    }

    #[test]
    fn claim_is_exclusive_and_release_arms_backoff() {
        let repo = format!("/tmp/remote-poll-test-{}/.git", std::process::id());
        // First claim wins; a second (a switch racing the ticker) is refused
        // while the first is still in flight.
        assert!(claim(&repo, 1_000, 60));
        assert!(!claim(&repo, 1_000, 60));
        // A failure releases the latch but arms the backoff window…
        release(&repo, 1_000, false, 300);
        assert!(!claim(&repo, 1_100, 0), "inside the backoff window");
        assert!(claim(&repo, 1_400, 0), "past the backoff window");
        // …and a success clears the streak, leaving only the min-interval floor.
        release(&repo, 1_400, true, 300);
        assert!(!claim(&repo, 1_410, 60), "inside the min-interval floor");
        assert!(claim(&repo, 1_500, 60));
        release(&repo, 1_500, true, 300);
    }
}

#[cfg(test)]
#[path = "platform/remote_poll_tests.rs"]
mod platform_remote_poll_tests;
