//! The PTY pane registry + spawn/layout helpers: `Panes` owns every live
//! `PtyPane` keyed by id, materializes a tab's `CenterTree` leaves on focus,
//! pre-warms neighbor tabs, replaces dead sole center panes, and resolves the
//! shell/tool argv new panes run.

use anyhow::Result;
use tokio::sync::mpsc as tokio_mpsc;

use termwiz::terminal::TerminalWaker;

use crate::compositor::Rect;
use crate::pane::{PaneEvent, PtyPane};
use crate::spawn_progress::SpawnProgress;

#[cfg(test)]
type TestDaemonSpawn = Box<dyn FnMut(&mut Panes, Option<&str>) -> Result<u32>>;
/// The `(argv, env)` a hooked test daemon spawn was asked to open.
#[cfg(test)]
type TestDaemonSpawnRecord = (Vec<String>, Vec<(String, String)>);
/// Test-only stand-in for the provider account read: given a leaf id, `Some`
/// forces an account-read refusal for it with `(reason, plain_shell_argv)`.
#[cfg(test)]
type TestAccountRefusal = Box<dyn FnMut(u32) -> Option<(String, Vec<String>)>>;
#[cfg(test)]
type TestArgvSpawn =
    Box<dyn FnMut(&mut Panes, &[String], Option<&std::path::Path>, Rect) -> Result<u32>>;

/// The shell argv used for new panes. Non-login interactive shells are the
/// default because login startup files are expensive and can trigger user
/// autostart logic inside the compositor. Set `THEGN_LOGIN_SHELL=1` to opt
/// back into login-shell semantics.
fn shell_argv_from(shell: &str, login: bool) -> Vec<String> {
    // Login/interactive flags are POSIX-shell dialect; pwsh/cmd take a bare
    // argv (there is no login mode to opt into).
    if !matches!(
        thegn_core::shellinv::flavor_of(shell),
        thegn_core::shellinv::ShellFlavor::Posix
    ) {
        return vec![shell.into()];
    }
    if login {
        return vec![shell.into(), "-l".into()];
    }
    let name = std::path::Path::new(shell)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    match name {
        // Common POSIX-ish shells support `-i` for interactive non-login mode.
        "bash" | "dash" | "fish" | "ksh" | "mksh" | "sh" | "zsh" => {
            vec![shell.into(), "-i".into()]
        }
        _ => vec![shell.into()],
    }
}

fn path_is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
}

/// Remove the compatibility wrapper used to scrub inherited Git selectors
/// before custom Git commands. Pane PTYs start from `env_clear()` and add only
/// `host_base_env()`'s allowlist (which excludes these names); `main` also
/// scrubs the process environment before threads start. Removing the wrapper
/// here preserves the actual program name shown by the pane.
fn strip_git_scrub_prefix(argv: &[String]) -> Option<&[String]> {
    if argv.first().map(String::as_str) != Some("env") {
        return None;
    }
    let vars = &thegn_core::util::GIT_ENV_VARS;
    let mut index = 1;
    let mut count = 0;
    while argv.get(index).map(String::as_str) == Some("-u") {
        let var = argv.get(index + 1)?.as_str();
        if !vars.contains(&var) {
            return None;
        }
        count += 1;
        index += 2;
    }
    if count == 0 || argv.get(index).map(String::as_str) != Some("--") {
        return None;
    }
    let tail = &argv[index + 1..];
    (!tail.is_empty()).then_some(tail)
}

pub(crate) fn spawn_failure_line(err: &anyhow::Error) -> String {
    let message = format!("{err:#}");
    // portable-pty 0.9 includes the complete CreateProcessW command line in
    // its error string. Pattern redaction cannot catch positional secrets, so
    // remove the embedded command and cwd while retaining the OS failure cause.
    let message = if let Some(start) = message.find("CreateProcessW `") {
        let error_start = start + "CreateProcessW ".len();
        if let Some(relative_cause) = message[error_start..].rfind(" failed: ") {
            let cause_start = error_start + relative_cause + " failed: ".len();
            format!(
                "{}CreateProcessW [command line redacted] failed: {}",
                &message[..start],
                &message[cause_start..]
            )
        } else {
            format!(
                "{}CreateProcessW [command line redacted]",
                &message[..start]
            )
        }
    } else {
        message
    };
    thegn_core::log_redact::redact_text_line(&message)
}

/// Which pane-daemon fallback a notice describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DaemonFallback {
    /// A new pane could not be daemon-backed and runs as an in-process PTY.
    Spawn,
    /// A saved daemon session could not be reattached; the pane is a fresh shell.
    Reattach,
    /// SSH-over-WebSocket attach failed; the pane took the next launch path.
    SshOverWss,
    /// Native provider-exec attach failed; the pane took the standard launch path.
    NativeExec,
}

impl DaemonFallback {
    const fn slot(self) -> usize {
        match self {
            DaemonFallback::Spawn => 0,
            DaemonFallback::Reattach => 1,
            DaemonFallback::SshOverWss => 2,
            DaemonFallback::NativeExec => 3,
        }
    }
}

/// At most one notice per fallback kind per process: a burst of N panes must not raise N notifications.
pub(crate) const DAEMON_FALLBACK_KINDS: usize = 4;

pub(crate) static DAEMON_FALLBACK_NOTED: [std::sync::atomic::AtomicBool; DAEMON_FALLBACK_KINDS] = [
    std::sync::atomic::AtomicBool::new(false),
    std::sync::atomic::AtomicBool::new(false),
    std::sync::atomic::AtomicBool::new(false),
    std::sync::atomic::AtomicBool::new(false),
];

/// True the first time `kind` is claimed on `flags`.
fn claim_daemon_fallback_notice(
    flags: &[std::sync::atomic::AtomicBool; DAEMON_FALLBACK_KINDS],
    kind: DaemonFallback,
) -> bool {
    !flags[kind.slot()].swap(true, std::sync::atomic::Ordering::Relaxed)
}

/// Fixed support-bundle pointer appended to pane fallback notices.
const FALLBACK_BUNDLE_HINT: &str =
    "Run `thegn doctor bundle` to collect the retained crash reports and logs.";

/// The user-facing text; `line` is ALREADY redacted (`spawn_failure_line`).
/// `crash_hint` is `crash_report_hint(..)` output (empty or a leading-space sentence).
fn daemon_fallback_notice(kind: DaemonFallback, line: &str, crash_hint: &str) -> String {
    let text = match kind {
        DaemonFallback::Spawn => format!(
            "pane daemon unavailable: {line}; this pane runs in-process and will not survive closing thegn"
        ),
        DaemonFallback::Reattach => format!(
            "could not reattach a saved pane session: {line}; opened a fresh pane instead (its previous process and scrollback are not restored)"
        ),
        DaemonFallback::SshOverWss => format!(
            "SSH-over-WebSocket attach failed: {line}; this pane fell back to the next launch path and may not be connected to the remote environment"
        ),
        DaemonFallback::NativeExec => format!(
            "provider exec attach failed: {line}; this pane fell back to the standard launch path and may not be connected to the remote session"
        ),
    };
    format!("{text}{crash_hint} {FALLBACK_BUNDLE_HINT}")
}

/// Pointer to the newest unacknowledged crash report (`reports` is newest last); empty when none.
fn crash_report_hint(reports: &[std::path::PathBuf]) -> String {
    let Some(newest) = reports.last() else {
        return String::new();
    };
    let path: String = newest
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    format!(" Newest unacknowledged crash report: {path}.")
}

/// Post the notice once per kind. A no-op without the compositor (CLI paths) and non-blocking (launch_notice::post hands the DB write to a Background thread).
fn note_daemon_fallback(
    flags: &[std::sync::atomic::AtomicBool; DAEMON_FALLBACK_KINDS],
    kind: DaemonFallback,
    worktree: &str,
    error: &anyhow::Error,
) -> bool {
    if !claim_daemon_fallback_notice(flags, kind) {
        return false;
    }
    if !thegn_core::msg::tui_active() {
        return true;
    }
    let line = spawn_failure_line(error);
    let owned_worktree = worktree.to_owned();
    let bg_line = line.clone();
    // The crash dir read is I/O, so it runs off the calling thread.
    let spawned = thegn_core::thread_name::try_spawn_named("thegn-fbnotice", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let hint = crash_report_hint(&thegn_core::diagnostics::unacknowledged_reports());
        crate::launch_notice::post(
            &owned_worktree,
            &daemon_fallback_notice(kind, &bg_line, &hint),
        );
    });
    if spawned.is_err() {
        // No thread: post the static text (no I/O) so the notice is never lost.
        crate::launch_notice::post(worktree, &daemon_fallback_notice(kind, &line, ""));
    }
    true
}

pub(crate) fn note_daemon_spawn_fallback(
    flags: &[std::sync::atomic::AtomicBool; DAEMON_FALLBACK_KINDS],
    worktree: &str,
    reason: &str,
) -> bool {
    note_daemon_fallback(
        flags,
        DaemonFallback::Spawn,
        worktree,
        &anyhow::anyhow!("{reason}"),
    )
}

fn materialize_fallback_cwd(
    worktree: &str,
    current: Option<std::path::PathBuf>,
    home: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    if !worktree.is_empty() {
        let path = std::path::PathBuf::from(worktree);
        return if path.is_dir() { Some(path) } else { home };
    }
    current.or(home)
}

/// Split the panes a failed materialize already spawned (THE-2004) into the
/// ones to detach and the ones to kill. A pane that warm-reattached a
/// pre-existing session (a persisted daemon session, an attach-on-open agent
/// session, or a native exec with a recorded session id) must be detached so
/// the user's server-side session survives for the next reattach; a freshly
/// opened pane is killed and reaped. Both lists are sorted for determinism.
fn materialize_rollback_plan(
    spawned: &std::collections::HashMap<u32, u32>,
    reattached: &std::collections::HashSet<u32>,
) -> (Vec<u32>, Vec<u32>) {
    let (mut detach, mut kill): (Vec<u32>, Vec<u32>) = spawned
        .values()
        .copied()
        .partition(|fresh| reattached.contains(fresh));
    detach.sort_unstable();
    kill.sort_unstable();
    (detach, kill)
}

fn git_scrubbed_env(env: &[(String, String)]) -> Vec<(String, String)> {
    env.iter()
        .filter(|(key, _)| !thegn_core::util::GIT_ENV_VARS.contains(&key.as_str()))
        .cloned()
        .collect()
}

/// A pane open's scrubbed `(argv, env)` plus the cleanup admission held
/// for the open.
type AdmittedOpen<'a> = (
    &'a [String],
    Vec<(String, String)>,
    crate::worktree_admission::PaneAdmission,
);

/// The guard every local pane open runs before it spawns: drop the Git
/// scrub wrapper from `argv`, drop inherited Git selectors from `env`, and
/// take cross-process cleanup admission (THE-728) for `root`. The returned
/// admission must be held until the spawn has happened.
fn admit_scrubbed_open<'a>(
    argv: &'a [String],
    env: &[(String, String)],
    root: Option<&std::path::Path>,
) -> Result<AdmittedOpen<'a>> {
    let argv = strip_git_scrub_prefix(argv).unwrap_or(argv);
    let env = git_scrubbed_env(env);
    let admission =
        crate::worktree_admission::admit_pane_open(root).map_err(|why| anyhow::anyhow!(why))?;
    Ok((argv, env, admission))
}

#[cfg(not(windows))] // the windows resolver delegates to util::shell()
fn command_on_path(name: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(name))
        .find(|candidate| path_is_executable_file(candidate))
        .map(|candidate| candidate.to_string_lossy().into_owned())
}

const PANE_SHELL_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);
const PANE_SHELL_CACHE_LIMIT: usize = 16;

type PaneShellKey = (
    Option<String>,
    Option<std::ffi::OsString>,
    Option<std::ffi::OsString>,
);
type PaneShellCache = std::collections::HashMap<PaneShellKey, (std::time::Instant, String)>;

fn cached_pane_shell(
    cache: &std::sync::Mutex<PaneShellCache>,
    key: PaneShellKey,
    now: std::time::Instant,
    is_available: impl Fn(&str) -> bool,
    resolve: impl FnOnce() -> String,
) -> String {
    let cached = cache.lock().ok().and_then(|entries| {
        entries.get(&key).and_then(|(at, shell)| {
            (now.saturating_duration_since(*at) < PANE_SHELL_CACHE_TTL).then(|| shell.clone())
        })
    });
    if let Some(shell) = cached {
        if is_available(&shell) {
            return shell;
        }
        if let Ok(mut entries) = cache.lock()
            && entries
                .get(&key)
                .is_some_and(|(_, current)| current == &shell)
        {
            entries.remove(&key);
        }
    }

    // PATH scans and executable checks can touch a slow or remote filesystem.
    // Resolve after releasing the process-wide mutex so other launches proceed.
    let shell = resolve();
    if let Ok(mut entries) = cache.lock() {
        if entries.len() >= PANE_SHELL_CACHE_LIMIT {
            entries.clear();
        }
        entries.insert(key, (now, shell.clone()));
    }
    shell
}

static PANE_SHELL_CACHE: std::sync::OnceLock<std::sync::Mutex<PaneShellCache>> =
    std::sync::OnceLock::new();

fn prepare_pane_shell_argv_with(
    cache: &std::sync::Mutex<PaneShellCache>,
    key: PaneShellKey,
    shell_env: Option<String>,
    login: bool,
    now: std::time::Instant,
    is_available: impl Fn(&str) -> bool,
    resolve: impl FnOnce(Option<String>) -> String,
) -> Vec<String> {
    let shell = cached_pane_shell(cache, key, now, is_available, || resolve(shell_env));
    shell_argv_from(&shell, login)
}

fn cached_pane_shell_only(
    cache: &std::sync::Mutex<PaneShellCache>,
    key: &PaneShellKey,
    now: std::time::Instant,
    is_available: impl Fn(&str) -> bool,
) -> Option<String> {
    let cached = cache.lock().ok().and_then(|entries| {
        entries.get(key).and_then(|(at, shell)| {
            (now.saturating_duration_since(*at) < PANE_SHELL_CACHE_TTL).then(|| shell.clone())
        })
    })?;
    if is_available(&cached) {
        return Some(cached);
    }
    if let Ok(mut entries) = cache.lock()
        && entries
            .get(key)
            .is_some_and(|(_, current)| current == &cached)
    {
        entries.remove(key);
    }
    None
}

/// Loop-owned fallbacks may use a warm shell result, but never start the cold
/// PATH scan there. Normal terminal spec preparation resolves misses off-loop.
pub(crate) fn cached_pane_shell_argv_or_default(
    _cfg: &thegn_core::config::Config,
) -> (String, Vec<String>) {
    let shell_env = std::env::var("SHELL").ok();
    let key = (
        shell_env.clone(),
        std::env::var_os("PATH"),
        std::env::var_os("COMSPEC"),
    );
    let cache = PANE_SHELL_CACHE.get_or_init(Default::default);
    let shell = cached_pane_shell_only(cache, &key, std::time::Instant::now(), |shell| {
        path_is_executable_file(std::path::Path::new(shell))
    })
    .unwrap_or_else(|| {
        #[cfg(windows)]
        {
            std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into())
        }
        #[cfg(not(windows))]
        {
            shell_env
                .as_deref()
                .filter(|shell| path_is_executable_file(std::path::Path::new(shell)))
                .map(|shell| shell.to_string())
                .unwrap_or_else(|| "/bin/sh".into())
        }
    });
    let login = std::env::var("THEGN_LOGIN_SHELL")
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes" | "YES"))
        .unwrap_or(false);
    let argv = shell_argv_from(&shell, login);
    if argv.is_empty() {
        ("sh".into(), vec![])
    } else {
        (argv[0].clone(), argv.into_iter().skip(1).collect())
    }
}

fn resolve_pane_shell_uncached(shell_env: Option<String>) -> String {
    if let Some(shell) = shell_env {
        let trimmed = shell.trim();
        if !trimmed.is_empty() && path_is_executable_file(std::path::Path::new(trimmed)) {
            return trimmed.to_string();
        }
    }

    // Windows has no `$SHELL` convention; the platform resolver (pwsh →
    // powershell → %COMSPEC%) is the whole story — the unix probe chain
    // below would bottom out at a nonexistent /bin/sh.
    #[cfg(windows)]
    {
        thegn_core::util::shell()
    }

    #[cfg(not(windows))]
    {
        for name in ["zsh", "bash", "fish", "sh"] {
            if let Some(shell) = command_on_path(name) {
                return shell;
            }
        }

        let user = std::env::var("USER").ok();
        for shell in fallback_shell_candidates(user.as_deref()) {
            if path_is_executable_file(std::path::Path::new(&shell)) {
                return shell;
            }
        }

        "/bin/sh".into()
    }
}

/// Well-known shell paths probed after `$SHELL` and `PATH` miss. The NixOS
/// per-user profile belongs to the *current* user (`$USER`); a user name that
/// could escape `/etc/profiles/per-user/` is skipped rather than probed.
#[cfg(not(windows))]
fn fallback_shell_candidates(user: Option<&str>) -> Vec<String> {
    let mut candidates = Vec::new();
    if let Some(user) = user
        .map(str::trim)
        .filter(|user| !user.is_empty() && !user.contains('/') && *user != "." && *user != "..")
    {
        candidates.push(format!("/etc/profiles/per-user/{user}/bin/zsh"));
    }
    candidates.extend(
        [
            "/run/current-system/sw/bin/zsh",
            "/bin/zsh",
            "/run/current-system/sw/bin/bash",
            "/bin/bash",
            "/run/current-system/sw/bin/sh",
            "/bin/sh",
        ]
        .map(String::from),
    );
    candidates
}

pub(crate) fn pane_shell_argv(
    _cfg: &thegn_core::config::Config,
    terminal_connection: &str,
) -> (String, Vec<String>) {
    let raw = if terminal_connection.is_empty() {
        let phase = crate::perf_timing::LaunchPhase::start("pane.shell_resolution");
        let shell_env = std::env::var("SHELL").ok();
        let path = std::env::var_os("PATH");
        let comspec = std::env::var_os("COMSPEC");
        let key = (shell_env.clone(), path, comspec);
        let login = std::env::var("THEGN_LOGIN_SHELL")
            .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes" | "YES"))
            .unwrap_or(false);
        let cache = PANE_SHELL_CACHE.get_or_init(Default::default);
        let argv = prepare_pane_shell_argv_with(
            cache,
            key,
            shell_env,
            login,
            std::time::Instant::now(),
            |shell| path_is_executable_file(std::path::Path::new(shell)),
            resolve_pane_shell_uncached,
        );
        phase.finish();
        argv
    } else {
        let mut words = terminal_connection_words(terminal_connection);
        if !matches!(words.first().map(String::as_str), Some("ssh" | "mosh")) {
            words.insert(0, "ssh".into());
        }
        words
    };
    if raw.is_empty() {
        return ("sh".to_string(), vec![]);
    }
    let exe = raw[0].clone();
    let args = raw.into_iter().skip(1).collect();
    (exe, args)
}

/// Split a persisted terminal connection into argv words. Quoted words retain
/// their argument boundaries; ordinary whitespace-separated connection strings
/// keep their existing interpretation.
pub(crate) fn terminal_connection_words(connection: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut started = false;
    for ch in connection.chars() {
        if escaped {
            // As in POSIX sh, a backslash inside double quotes escapes only
            // `"`, `\`, `$` and a backtick; before anything else it is a
            // literal character (`"C:\keys\id"` keeps its separators).
            if quote == Some('"') && !matches!(ch, '"' | '\\' | '$' | '`') {
                word.push('\\');
            }
            word.push(ch);
            escaped = false;
            started = true;
        } else if ch == '\\' && quote != Some('\'') {
            escaped = true;
            started = true;
        } else if let Some(active_quote) = quote {
            if ch == active_quote {
                quote = None;
            } else {
                word.push(ch);
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            started = true;
        } else if ch.is_whitespace() {
            if started {
                words.push(std::mem::take(&mut word));
                started = false;
            }
        } else {
            word.push(ch);
            started = true;
        }
    }
    if escaped {
        word.push('\\');
    }
    if started {
        words.push(word);
    }
    words
}

/// Encode argv as a readable command string suitable for terminal persistence.
/// Bare words stay readable while whitespace and shell quote characters are
/// escaped so they return as one word through `terminal_connection_words`.
pub(crate) fn terminal_connection_string(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || "-_./=:@".contains(ch))
            {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build a [`crate::agent::LaunchSpec`] for a terminal connection (local shell /
/// ssh / mosh). Requested local sandbox backends are admitted against the
/// isolation floor after resolution, including host fallbacks. This is the
/// single spec builder shared by every terminal spawn, all of which run
/// OFF-THREAD (the lazy materialize in `handlers::materialize` and the run-loop
/// prewarm worker, both on `spawn_blocking`): `sandbox_wrap_shell` below shells
/// out to git, so this must not be called on the event loop.
#[cfg(test)]
pub(crate) fn terminal_launch_spec(
    cfg: &thegn_core::config::Config,
    connection: &str,
    sandbox_backend: &str,
) -> anyhow::Result<crate::agent::LaunchSpec> {
    terminal_launch_spec_for_group(cfg, connection, sandbox_backend, "terminal")
}

/// Group-aware terminal spec builder used by production terminal launches so a
/// refusal identifies the actual standalone terminal in halt remediation text.
pub(crate) fn terminal_launch_spec_for_group(
    cfg: &thegn_core::config::Config,
    connection: &str,
    sandbox_backend: &str,
    group_name: &str,
) -> anyhow::Result<crate::agent::LaunchSpec> {
    let backend = sandbox_backend.trim();
    let sandbox_requested =
        connection.is_empty() && !backend.is_empty() && backend != "host" && backend != "none";
    let (cmd, args, prepared) = if sandbox_requested {
        std::thread::scope(|scope| {
            let argv_task = scope.spawn(|| {
                let phase =
                    crate::perf_timing::LaunchPhase::start("pane.terminal_argv_preparation");
                let argv = pane_shell_argv(cfg, connection);
                phase.finish();
                argv
            });
            let sandbox_task = scope.spawn(|| {
                let phase = crate::perf_timing::LaunchPhase::start("pane.sandbox_backend_and_spec");
                let spec = sandbox_prepare_shell(cfg, backend);
                phase.finish();
                spec
            });
            let argv = argv_task
                .join()
                .map_err(|_| anyhow::anyhow!("terminal argv preparation panicked"))?;
            let prepared = sandbox_task
                .join()
                .map_err(|_| anyhow::anyhow!("terminal sandbox preparation panicked"))??;
            Ok::<_, anyhow::Error>((argv.0, argv.1, prepared))
        })?
    } else {
        let phase = crate::perf_timing::LaunchPhase::start("pane.terminal_argv_preparation");
        let (cmd, args) = pane_shell_argv(cfg, connection);
        phase.finish();
        (cmd, args, None)
    };
    let mut argv = vec![cmd];
    argv.extend(args);
    // Wrap a LOCAL shell in the chosen sandbox. Remote ssh/mosh terminals are
    // isolated remotely and never enter the local no-backend branch. No
    // container ensure/create/pull happens while building the wrap — the sandbox command
    // self-provisions at exec (bwrap runs immediately, `podman run` pulls on
    // first use) — but resolution itself is NOT free: `sandbox_wrap_shell`
    // runs a git subprocess and probes backends, which is why
    // every caller of this builder runs off-thread.
    if sandbox_requested {
        let wrapped_result = prepared
            .map(|prepared| wrap_prepared_shell(prepared, &argv).map(Some))
            .unwrap_or(Ok(None));
        let wrapped = match wrapped_result {
            Err(error) => return Err(error.context("sandbox entry refused")),
            Ok(Some(wrapped)) => wrapped,
            Ok(None) => {
                let mut warnings = Vec::new();
                let admission = match admit_terminal(
                    &terminal_sandbox_config(&cfg.sandbox, backend),
                    backend,
                    TerminalOutcome::HostFallback,
                    &mut warnings,
                ) {
                    Ok(admission) => admission,
                    Err(error) => {
                        return Err(crate::agent::SandboxHalt {
                            env_name: group_name.into(),
                            placement: "local".into(),
                            reason: format!(
                                "sandbox backend `{backend}` is unavailable; {error:#}; {}",
                                thegn_core::sandbox_floor::no_backend_fix_here()
                            ),
                            ask: true,
                            dormant: None,
                            sealed_home: false,
                        }
                        .into());
                    }
                };
                let warning = format!(
                    "terminal: requested sandbox `{backend}` is unavailable here — opened a host shell \
                     (install/start it, or choose `host` for this terminal)"
                );
                warnings.insert(0, warning);
                thegn_core::msg::warn(&warnings[0]);
                return Ok(admitted_terminal_spec(
                    admission,
                    cap_local_shell(connection, argv),
                    "host".to_string(),
                    warnings,
                    true,
                    None,
                ));
            }
        };
        // The label comes from the argv we are about to exec, NEVER from the
        // request. `sandbox_wrap_shell` resolves through the backend chain, so a
        // requested runtime that isn't running (no podman machine, dockerd down)
        // comes back as a plain host shell — and stamping the request here is
        // what made a bare `sh -lc` claim to be rootless podman.
        let truth = thegn_core::sandbox_truth::reconcile(backend, &wrapped.argv);
        if !truth.degraded {
            let mut warnings = Vec::new();
            let admission = admit_terminal(
                &terminal_sandbox_config(&cfg.sandbox, backend),
                backend,
                TerminalOutcome::Wrapped(wrapped.isolation),
                &mut warnings,
            )
            .map_err(|error| error.context("sandbox entry refused"))?;
            if let Some(note) = wrapped.network_note.as_deref() {
                thegn_core::msg::warn(note);
            }
            let degraded = finish_wrapped_terminal(&wrapped, &mut warnings);
            return Ok(admitted_terminal_spec(
                admission,
                wrapped.argv,
                truth.label,
                warnings,
                degraded,
                wrapped.secret_env_file,
            ));
        }
        // THE-215: a sealed terminal that came back uncontained is refused, not
        // downgraded to a labelled host shell.
        if cfg.sandbox.profile.hides_home() {
            anyhow::bail!(
                "profile `{}` requires a sandbox that hides $HOME, but the launch degraded to \
                 the host; refusing. Standalone terminal tabs follow the global [sandbox] \
                 profile: set `profile = \"standard\"` in trusted config for compatibility.",
                cfg.sandbox.profile.as_str()
            );
        }
        if let Some(w) = truth.warning.as_deref() {
            thegn_core::msg::warn(w);
        }
        let mut warnings = truth.warning.into_iter().collect::<Vec<_>>();
        let admission = admit_terminal(
            &terminal_sandbox_config(&cfg.sandbox, backend),
            backend,
            TerminalOutcome::DegradedToHost,
            &mut warnings,
        )
        .map_err(|error| error.context("sandbox entry refused"))?;
        // Containment was asked for and not delivered: fall through to the plain
        // host shell, labelled `host`, carrying the reason so the pane can say so.
        return Ok(admitted_terminal_spec(
            admission,
            // Uncontained, but still capped — see `cap_local_shell`.
            cap_local_shell(connection, argv),
            "host".to_string(),
            warnings,
            true,
            None,
        ));
    }
    Ok(crate::agent::LaunchSpec {
        argv: cap_local_shell(connection, argv),
        cwd: None,
        env: vec![],
        secret_env_file: None,
        backend: "host".to_string(),
        warnings: vec![],
        degraded: false,
        // An ssh/mosh terminal runs on the remote end, not as a local host shell.
        remote: !connection.is_empty(),
        provider_sandbox: false,
    })
}

fn finish_wrapped_terminal(wrapped: &WrappedShell, warnings: &mut Vec<String>) -> bool {
    let degraded = !warnings.is_empty();
    if let Some(note) = &wrapped.network_note {
        warnings.push(note.clone());
    }
    degraded
}

fn admitted_terminal_spec(
    admission: crate::sandbox_admission::Admission,
    argv: Vec<String>,
    backend: String,
    warnings: Vec<String>,
    degraded: bool,
    secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
) -> crate::agent::LaunchSpec {
    tracing::debug!(
        target: "thegn::sandbox",
        class = admission.class().as_str(),
        enforcement = admission.enforcement().as_str(),
        "terminal sandbox admission"
    );
    crate::agent::LaunchSpec {
        argv,
        cwd: None,
        env: vec![],
        secret_env_file,
        backend,
        warnings,
        degraded,
        remote: false,
        provider_sandbox: false,
    }
}

#[derive(Clone, Copy)]
enum TerminalOutcome {
    HostFallback,
    Wrapped(thegn_core::capabilities::IsolationClass),
    DegradedToHost,
}

fn admit_terminal(
    sb: &thegn_core::config::SandboxConfig,
    requested: &str,
    outcome: TerminalOutcome,
    warnings: &mut Vec<String>,
) -> anyhow::Result<crate::sandbox_admission::Admission> {
    let actual = match outcome {
        TerminalOutcome::HostFallback | TerminalOutcome::DegradedToHost => {
            thegn_core::capabilities::IsolationClass::HostProcess
        }
        TerminalOutcome::Wrapped(class) => class,
    };
    crate::sandbox_admission::admit(sb, actual, "terminal", false, warnings)
        .map_err(|error| error.context(format!("requested terminal sandbox `{requested}`")))
}

fn terminal_sandbox_config(
    sandbox: &thegn_core::config::SandboxConfig,
    backend: &str,
) -> thegn_core::config::SandboxConfig {
    let mut effective = sandbox.clone();
    effective.enabled = true;
    effective.backend = thegn_core::config::SandboxBackend::from_str_validated(backend)
        .unwrap_or(thegn_core::config::SandboxBackend::Auto);
    effective
}

/// Apply the resource ceiling to a terminal pane that is running **uncontained**
/// on the host — either because no runtime was asked for (`host`/`none`) or
/// because the one that was asked for could not be delivered.
///
/// Capping is not sandboxing. Both of those panes have no kernel boundary, and
/// neither is a reason to also leave them without a CPU/memory ceiling: they run
/// the same builds as a contained pane. Before this they escaped `thegn.slice`
/// entirely, so the aggregate cap governed nothing on a host with no container
/// runtime — the ordinary case.
///
/// Only local panes. A remote (ssh/mosh) terminal is bounded by the far end, and
/// capping the local ssh client would throttle the terminal rather than the work.
fn cap_local_shell(connection: &str, argv: Vec<String>) -> Vec<String> {
    if !connection.is_empty() {
        return argv;
    }
    thegn_core::sandbox_cpucap::wrap_uncontained_pane_argv(argv)
}

#[derive(Debug)]
struct WrappedShell {
    argv: Vec<String>,
    secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
    isolation: thegn_core::capabilities::IsolationClass,
    network_note: Option<String>,
}

struct PreparedShell {
    spec: thegn_core::sandbox::SandboxSpec,
    isolation: thegn_core::capabilities::IsolationClass,
    network_note: Option<String>,
}

#[derive(Debug)]
struct SelectedRuntimeFailed {
    backend: thegn_core::sandbox::Backend,
    reason: String,
}

impl std::fmt::Display for SelectedRuntimeFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.backend.label(), self.reason)
    }
}

impl std::error::Error for SelectedRuntimeFailed {}

fn drop_failed_backend_from_chain(chain: &mut Vec<String>, failed: thegn_core::sandbox::Backend) {
    chain.retain(|candidate| thegn_core::sandbox::Backend::parse(candidate) != Some(failed));
}

fn resolve_shell_with_retry<T>(
    sandbox: &mut thegn_core::config::SandboxConfig,
    automatic: bool,
    mut resolve: impl FnMut(&thegn_core::config::SandboxConfig) -> Option<T>,
    mut preflight: impl FnMut(&T) -> anyhow::Result<()>,
) -> anyhow::Result<Option<T>> {
    let mut retried = false;
    loop {
        let Some(selected) = resolve(sandbox) else {
            return Ok(None);
        };
        match preflight(&selected) {
            Ok(()) => return Ok(Some(selected)),
            Err(error) => {
                let Some(unavailable) = error.downcast_ref::<SelectedRuntimeFailed>() else {
                    return Err(error);
                };
                let failed = unavailable.backend;
                thegn_core::sandbox_backend::invalidate_probe(
                    &thegn_core::placement::Placement::Local,
                    failed,
                );
                if !automatic || retried {
                    return Err(error);
                }
                retried = true;
                drop_failed_backend_from_chain(&mut sandbox.backend_chain, failed);
            }
        }
    }
}

fn terminal_backend_preflight(spec: &thegn_core::sandbox::SandboxSpec) -> anyhow::Result<()> {
    if spec.backend.is_oci() || spec.backend == thegn_core::sandbox::Backend::Bwrap {
        return terminal_backend_preflight_with(
            spec,
            thegn_core::sandbox_backend::preflight_launch,
        );
    }
    Ok(())
}

fn terminal_backend_preflight_with(
    spec: &thegn_core::sandbox::SandboxSpec,
    probe: impl FnOnce(&thegn_core::sandbox::SandboxSpec) -> thegn_core::sandbox_backend::LaunchProbe,
) -> anyhow::Result<()> {
    match probe(spec) {
        thegn_core::sandbox_backend::LaunchProbe::Present => Ok(()),
        thegn_core::sandbox_backend::LaunchProbe::Unavailable(reason) => {
            Err(anyhow::Error::new(SelectedRuntimeFailed {
                backend: spec.backend,
                reason,
            }))
        }
        thegn_core::sandbox_backend::LaunchProbe::Indeterminate(reason) => Err(anyhow::anyhow!(
            "{} preflight indeterminate: {reason}",
            spec.backend.label()
        )),
    }
}

/// Build the sandbox-wrapping argv for a local terminal shell: force the chosen
/// `backend` into a [`thegn_core::sandbox::SandboxSpec`] anchored at `$HOME`
/// and `exec` the shell inside it (via
/// [`thegn_core::sandbox::enter_argv`]). Returns `Ok(None)` when the backend
/// name is unknown or the spec can't be built (e.g. sandboxing disabled); the
/// caller labels and admits that host fallback against the isolation floor.
/// Invalid volume input is an error and becomes a visible refusal at the caller.
/// No provisioning happens here, but this is NOT loop-safe:
/// `resolve_placed` shells out to `git rev-parse`, and backend availability
/// probing can run
/// `sudo -n podman version` — run it off-thread (`handlers::materialize` /
/// the prewarm worker do).
#[cfg(test)]
fn sandbox_wrap_shell(
    cfg: &thegn_core::config::Config,
    backend: &str,
    shell_argv: &[String],
) -> anyhow::Result<Option<WrappedShell>> {
    let Some(prepared) = sandbox_prepare_shell(cfg, backend)? else {
        return Ok(None);
    };
    Ok(Some(wrap_prepared_shell(prepared, shell_argv)?))
}

fn sandbox_prepare_shell(
    cfg: &thegn_core::config::Config,
    backend: &str,
) -> anyhow::Result<Option<PreparedShell>> {
    // Invalid configured sources remain a refusal even when HOME or the
    // requested backend is unavailable; neither may produce a host fallback.
    thegn_core::sandbox::admit_volume_sources(cfg.sandbox.volumes.keys().map(String::as_str))?;
    // THE-215: a sealed profile never degrades to a host shell. Every
    // "no sandbox" outcome below becomes a visible refusal instead. The per-worktree
    // profile verb does not affect these standalone terminal tabs; they use global config.
    let sealed = cfg.sandbox.profile.hides_home();
    let refuse = |why: &str| -> anyhow::Result<Option<PreparedShell>> {
        anyhow::bail!(
            "profile `{}` requires a sandbox that hides $HOME, but {why}; refusing a host shell. Standalone terminal tabs follow the global [sandbox] profile: set `profile = \"standard\"` in trusted config for compatibility.",
            cfg.sandbox.profile.as_str()
        )
    };
    let Ok(be) = thegn_core::config::SandboxBackend::from_str_validated(backend) else {
        return if sealed {
            refuse("the requested backend is unknown")
        } else {
            Ok(None)
        };
    };
    let home = match std::env::var("HOME").ok().filter(|h| !h.is_empty()) {
        Some(home) => home,
        None if sealed => return refuse("$HOME is unset"),
        None => return Ok(None),
    };
    let mut sb = cfg.sandbox.clone();
    sb.enabled = true;
    sb.backend = be;
    let loc = thegn_core::remote::GitLoc::Local(std::path::PathBuf::from(&home));
    let name = thegn_core::sandbox::container_name(&home);
    let automatic = be == thegn_core::config::SandboxBackend::Auto;
    // `on_missing = "fail"` refuses THIS tab with the resolver's message.
    let mut missing: Option<thegn_core::sandbox_backend::SandboxMissing> = None;
    let selected = resolve_shell_with_retry(
        &mut sb,
        automatic,
        |sandbox| {
            let resolved = thegn_core::sandbox::resolve_placed(
                sandbox,
                &loc,
                &name,
                sandbox.profile,
                thegn_core::placement::Placement::Local,
            );
            let mut spec = match resolved {
                Ok(spec) => spec?,
                Err(error) => {
                    missing = Some(error);
                    return None;
                }
            };
            if should_auto_enable_nix_daemon_for_local_terminal(
                sandbox,
                &spec,
                cfg!(target_os = "linux") && std::path::Path::new("/etc/NIXOS").exists(),
            ) {
                thegn_core::sandbox::add_nix_daemon_access(&mut spec);
            }
            Some(spec)
        },
        terminal_backend_preflight,
    )?;
    if let Some(error) = missing {
        return Err(error.into());
    }
    let Some(spec) = selected else {
        return if sealed {
            refuse("no usable backend resolved")
        } else {
            Ok(None)
        };
    };
    finalize_terminal_shell(spec, crate::handlers::startup::daemon_active(cfg)).map(Some)
}

fn finalize_terminal_shell(
    mut spec: thegn_core::sandbox::SandboxSpec,
    daemon_persistent: bool,
) -> anyhow::Result<PreparedShell> {
    // Terminal-connection tabs are center panes routed through the pane daemon,
    // so a local bwrap terminal must drop `--die-with-parent` to survive UI
    // detach (see the daemon-persistent gate in `sandbox::enter_argv`).
    spec.daemon_persistent = daemon_persistent;
    // THE-215: a sealed terminal must hide the host `$HOME`. This pane is
    // anchored AT `$HOME`, so the worktree mount would bind it wholesale — the
    // gate sees that (and any other exposure) and the launch is refused visibly.
    if let Some(miss) = thegn_core::sandbox_floor::home_gate(&spec) {
        anyhow::bail!("{miss}");
    }
    let isolation = spec.capabilities().isolation;
    let network_note = thegn_core::sandbox::hostname_rules_note(&spec);
    Ok(PreparedShell {
        spec,
        isolation,
        network_note,
    })
}

fn wrap_prepared_shell(
    prepared: PreparedShell,
    shell_argv: &[String],
) -> anyhow::Result<WrappedShell> {
    // `enter_argv` execs `inner` as the pane's foreground program; the shell
    // argv (path + login flags) is the interactive shell that owns the pane.
    let inner = shell_words_join(shell_argv);
    let entered =
        thegn_core::sandbox::enter_argv_guarded(&prepared.spec, &inner).map_err(|error| {
            let hint = error.remediation_hint();
            anyhow::Error::new(error).context(hint)
        })?;
    let (argv, secret_env_file) = entered.into_parts();
    Ok(WrappedShell {
        argv,
        secret_env_file,
        isolation: prepared.isolation,
        network_note: prepared.network_note,
    })
}

/// Grant Nix daemon access to a standalone interactive terminal only after the
/// resolver proves the actual backend is local host-toolchain isolation. An OCI
/// fallback may use a remote engine, so it never receives this automatic grant.
/// Generic agent/automation sandboxes treat an omitted setting as off.
fn should_auto_enable_nix_daemon_for_local_terminal(
    sandbox: &thegn_core::config::SandboxConfig,
    spec: &thegn_core::sandbox::SandboxSpec,
    nixos_host: bool,
) -> bool {
    sandbox.nix_daemon.is_none()
        && nixos_host
        && !sandbox.profile.hides_home()
        && spec.placement.is_local()
        && spec.backend.is_host_toolchain()
        && spec.network == thegn_core::config::Network::Nat
        && sandbox.network_allow.is_empty()
        && sandbox.network_block.is_empty()
        && spec.network_allow.is_empty()
        && spec.network_block.is_empty()
        && !sandbox.network_audit
        && spec.vpn.is_none()
}

/// Join a shell argv into a single command string for `sh -lc` execution,
/// single-quoting any element that isn't a bare word so paths/flags survive.
fn shell_words_join(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if !a.is_empty()
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:".contains(c))
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn tool_drawer_argv(command: &str) -> Vec<String> {
    thegn_core::shellinv::exec_argv(&thegn_core::util::shell(), command.trim())
}

// The drawer file manager's config-home seeding + `YAZI_CONFIG_HOME` env moved
// behind the `thegn_core::file_manager` seam (`prepare` + `spawn_spec`), so the
// generic pane code no longer names a vendor.

/// The global pane registry. A tab's panes are identified by the real ids in its
/// `CenterTree`; this just owns the live `PtyPane`s keyed by id.
pub(crate) struct Panes {
    pub(crate) table: std::collections::HashMap<u32, PtyPane>,
    next_id: u32,
    /// Correlation token active while a worker result is being materialized.
    pub(crate) active_request_id: Option<crate::perf_timing::PaneRequestId>,
    /// Current materialize owner for each group/tab key; stale workers cannot
    /// release a newer retry's in-flight reservation.
    pub(crate) materialize_owners:
        std::collections::HashMap<(String, usize), Option<crate::perf_timing::PaneRequestId>>,
    /// Request IDs allocated when user gestures reserve their pane leaves.
    pub(crate) leaf_request_ids: std::collections::HashMap<u32, crate::perf_timing::PaneRequestId>,
    /// Leaves that stay in the layout but are never materialized: their
    /// session is gone and a replacement shell may already be running, so only
    /// the user may decide what happens next. Leaf ids are never reused.
    pub(crate) held_leaves: std::collections::HashSet<u32>,
    tx: tokio_mpsc::Sender<PaneEvent>,
    /// Pulsed by reader threads after each send so the main loop's blocking
    /// `poll_input(None)` wakes to drain PTY output. `None` in unit tests that
    /// construct `Panes` without a live terminal.
    waker: Option<TerminalWaker>,
    /// Wall-clock time each pane was spawned. Used by the crash debounce: if a
    /// pane exits within the threshold it's counted as a crash even if it wrote
    /// output (bwrap prints an error message before dying).
    pub(crate) spawn_times: std::collections::HashMap<u32, std::time::Instant>,
    /// Start stamps retained until each pane's first output, which is an
    /// explicit shell-readiness proxy rather than a prompt detector.
    launch_started_at: std::collections::HashMap<u32, std::time::Instant>,
    /// Repo file last opened by the UI in each editor pane (absolute path).
    editor_files: std::collections::HashMap<u32, String>,
    /// Pane id -> `agent_dispatches` row id for a pane the UI launched as a
    /// tracker dispatch's agent (THE-733). The daemon session id is announced
    /// asynchronously, so the row cannot be stamped at spawn; the pane's exit
    /// binds the session to this row before attribution, so a plain shell
    /// exiting in the same worktree can never be mistaken for the agent.
    pub(crate) dispatch_panes: std::collections::HashMap<u32, i64>,
    /// The host tokio runtime handle, used to drive native-exec (`Stream`) panes'
    /// relay tasks. Captured at construction (present at runtime); `None` in unit
    /// tests that build `Panes` outside a runtime.
    rt: Option<tokio::runtime::Handle>,
    /// `[replay]` config — when `enabled`, each newly spawned pane gets a
    /// recording ring attached. `None`/disabled ⇒ panes record nothing.
    replay_cfg: Option<thegn_core::config::ReplayConfig>,
    /// `[daemon]` config — when `enabled`, new local panes route through the
    /// pane daemon (control plane) and survive UI exit. `None` ⇒ today's
    /// in-process PTYs, byte-for-byte.
    daemon_cfg: Option<thegn_core::config::DaemonConfig>,
    /// Explicit scoped control peer selected for this compositor process.
    control_addr: Option<thegn_svc::control::client::ControlAddr>,
    /// Test-only replacement for the daemon's external attach effect. The
    /// production route still enters through `spawn_daemon_backed`; the hook
    /// keeps drain tests from starting a real user daemon while exercising the
    /// same selection and graft path.
    #[cfg(test)]
    test_daemon_spawn: Option<TestDaemonSpawn>,
    /// Test-only record of the `(argv, env)` each hooked daemon spawn was
    /// asked to open, so tests can check what reached the daemon route.
    #[cfg(test)]
    test_daemon_spawn_log: Vec<TestDaemonSpawnRecord>,
    /// Test-only account-read refusal per leaf (see `TestAccountRefusal`).
    #[cfg(test)]
    test_account_refusal: Option<TestAccountRefusal>,
    #[cfg(test)]
    test_argv_spawn: Option<TestArgvSpawn>,
    /// Spawn-progress trackers (THE-213) for panes waiting for their first
    /// shell prompt, keyed by pane id. Created at the materialize fork from
    /// a pending leaf tracker; retired by the drain on the pane's first
    /// output; pruned by the per-frame derive past its 30 s bound.
    pub(crate) spawn_progress: std::collections::HashMap<u32, SpawnProgress>,
    /// Spawn-progress trackers between a materialize kick and the fork,
    /// keyed by the still-missing leaf id. The fork moves them into
    /// [`Panes::spawn_progress`]; a raced direct spawn, restore, or the
    /// 30 s bound prunes them in the derive.
    pub(crate) spawn_pending:
        std::collections::HashMap<crate::spawn_progress::PendingKey, SpawnProgress>,
}

/// The persisted session a native provider-exec pane may reattach: only one
/// recorded by the same provider in the same sandbox. A `daemon` session (the
/// leaf ran through the pane daemon last time) or one from a replaced sandbox
/// names nothing on this exec API, so the leaf opens fresh instead.
fn native_reattach_session(
    persisted: Option<&crate::session::ProviderSession>,
    provider_name: &str,
    sandbox_id: &str,
) -> Option<String> {
    persisted
        .filter(|s| {
            s.provider.trim().eq_ignore_ascii_case(provider_name.trim()) && s.id == sandbox_id
        })
        .map(|s| s.session.clone())
}

impl Panes {
    /// Spawn a PTY under its reserved layout leaf id. Normal pane allocation
    /// is monotonic, so a reserved leaf must temporarily be the allocator's
    /// next id; otherwise materialization would bind the tree to a different
    /// pane. The high-water mark is restored afterwards.
    pub(crate) fn spawn_for_leaf(
        &mut self,
        leaf: u32,
        spawn: impl FnOnce(&mut Self) -> Result<u32>,
    ) -> Result<u32> {
        anyhow::ensure!(
            !self.table.contains_key(&leaf),
            "pane leaf {leaf} is already live"
        );
        let high_water = self.next_id;
        self.next_id = leaf;
        let result = spawn(self);
        self.next_id = high_water.max(leaf.saturating_add(1));
        let spawned = result?;
        if spawned != leaf {
            self.table.remove(&spawned);
            anyhow::bail!("materialized pane identity changed: expected {leaf}, got {spawned}");
        }
        Ok(leaf)
    }

    #[cfg(test)]
    pub(crate) fn new(tx: tokio_mpsc::Sender<PaneEvent>) -> Self {
        Self {
            table: std::collections::HashMap::new(),
            next_id: 1,
            active_request_id: None,
            materialize_owners: std::collections::HashMap::new(),
            leaf_request_ids: std::collections::HashMap::new(),
            held_leaves: std::collections::HashSet::new(),
            tx,
            waker: None,
            spawn_times: std::collections::HashMap::new(),
            launch_started_at: std::collections::HashMap::new(),
            editor_files: std::collections::HashMap::new(),
            dispatch_panes: std::collections::HashMap::new(),
            rt: tokio::runtime::Handle::try_current().ok(),
            replay_cfg: None,
            daemon_cfg: None,
            control_addr: None,
            #[cfg(test)]
            test_daemon_spawn: None,
            #[cfg(test)]
            test_daemon_spawn_log: Vec::new(),
            #[cfg(test)]
            test_account_refusal: None,
            #[cfg(test)]
            test_argv_spawn: None,
            spawn_progress: std::collections::HashMap::new(),
            spawn_pending: std::collections::HashMap::new(),
        }
    }

    /// Insert a lightweight test-only pane under `id` so pane-reaping paths
    /// (e.g. resident-pool eviction) have a real table entry to remove. No PTY
    /// is spawned.
    #[cfg(test)]
    pub(crate) fn insert_test_pane(&mut self, id: u32) {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel::<thegn_svc::provider::ExecControl>(1);
        self.table.insert(id, PtyPane::test_stream(ctrl_tx, 24, 80));
    }

    /// Insert a test pane and attach replay through the same config gate used
    /// after production pane materialization.
    #[cfg(test)]
    pub(crate) fn insert_test_recorded_pane(
        &mut self,
        id: u32,
        cfg: &thegn_core::config::ReplayConfig,
    ) {
        self.set_replay_config(cfg.clone());
        self.insert_test_pane(id);
        self.maybe_record(id, 24, 80);
    }

    /// Insert a daemon-shaped test pane without creating a relay or socket.
    #[cfg(test)]
    pub(crate) fn insert_test_daemon_pane(&mut self, session: String) -> u32 {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel::<thegn_svc::provider::ExecControl>(1);
        let id = self.next_id;
        self.next_id += 1;
        self.table
            .insert(id, PtyPane::test_daemon_stream(ctrl_tx, session, 24, 80));
        id
    }

    /// Insert a pane that attaches `session` through the real relay over
    /// `source`, as the daemon route does.
    #[cfg(test)]
    pub(crate) fn insert_test_attach_pane(
        &mut self,
        source: std::sync::Arc<dyn crate::pane_source::ExecSource>,
        session: String,
    ) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        let open = crate::pane::ExecOpen::Attach {
            session,
            cols: 80,
            rows: 24,
            fallback: crate::pane::ExecFallback::Prepared(thegn_svc::provider::ExecSpec {
                argv: vec!["/bin/sh".into()],
                tty: true,
                cols: 80,
                rows: 24,
                env: Vec::new(),
                cwd: None,
            }),
        };
        let pane = PtyPane::spawn_stream(
            id,
            source,
            "daemon".into(),
            "local".into(),
            open,
            "sh".into(),
            24,
            80,
            self.tx.clone(),
            None,
            &tokio::runtime::Handle::current(),
            None,
        );
        self.table.insert(id, pane);
        id
    }

    pub(crate) fn with_waker(tx: tokio_mpsc::Sender<PaneEvent>, waker: TerminalWaker) -> Self {
        Self {
            table: std::collections::HashMap::new(),
            next_id: 1,
            active_request_id: None,
            materialize_owners: std::collections::HashMap::new(),
            leaf_request_ids: std::collections::HashMap::new(),
            held_leaves: std::collections::HashSet::new(),
            tx,
            waker: Some(waker),
            spawn_times: std::collections::HashMap::new(),
            launch_started_at: std::collections::HashMap::new(),
            editor_files: std::collections::HashMap::new(),
            dispatch_panes: std::collections::HashMap::new(),
            rt: tokio::runtime::Handle::try_current().ok(),
            replay_cfg: None,
            daemon_cfg: None,
            control_addr: None,
            #[cfg(test)]
            test_daemon_spawn: None,
            #[cfg(test)]
            test_daemon_spawn_log: Vec::new(),
            #[cfg(test)]
            test_account_refusal: None,
            #[cfg(test)]
            test_argv_spawn: None,
            spawn_progress: std::collections::HashMap::new(),
            spawn_pending: std::collections::HashMap::new(),
        }
    }

    /// Install the `[replay]` config so subsequently spawned panes attach a
    /// recording ring when replay is enabled. Called at startup and on config
    /// reload.
    pub(crate) fn set_replay_config(&mut self, cfg: thegn_core::config::ReplayConfig) {
        self.replay_cfg = if cfg.enabled { Some(cfg) } else { None };
    }

    pub(crate) fn note_editor_file(&mut self, id: u32, path: String) {
        self.editor_files
            .retain(|pane_id, _| self.table.contains_key(pane_id));
        if self.table.contains_key(&id) {
            self.editor_files.insert(id, path);
        }
    }

    pub(crate) fn editor_file(&self, id: u32) -> Option<&str> {
        self.table
            .contains_key(&id)
            .then(|| self.editor_files.get(&id).map(String::as_str))
            .flatten()
    }

    /// Install the `[daemon]` config: when enabled, subsequently spawned local
    /// panes route through the pane daemon (surviving UI exit). Called at
    /// startup and on config reload; existing panes keep their transport.
    pub(crate) fn set_daemon_config(&mut self, cfg: thegn_core::config::DaemonConfig) {
        self.daemon_cfg = if cfg.enabled { Some(cfg) } else { None };
    }

    pub(crate) fn set_control_addr(
        &mut self,
        addr: Option<thegn_svc::control::client::ControlAddr>,
    ) {
        self.control_addr = addr;
    }

    /// Whether the daemon route is installed for new local panes — the exact
    /// gate `materialize_with_specs`' warm-reattach branch tests, so
    /// the drain's disabled-daemon claim (`handlers::provision::drain_specs`)
    /// agrees by construction with the fallback materialize will take.
    pub(crate) fn daemon_route_enabled(&self) -> bool {
        self.daemon_cfg.is_some()
    }

    /// Install a test-only daemon attach effect. The real production method
    /// remains the caller, so tests still traverse the daemon-backed branch
    /// without connecting to or spawning a user daemon.
    #[cfg(test)]
    pub(crate) fn set_test_daemon_spawn(
        &mut self,
        effect: impl FnMut(&mut Panes, Option<&str>) -> Result<u32> + 'static,
    ) {
        self.test_daemon_spawn = Some(Box::new(effect));
    }

    /// Install a test-only account-read refusal: for a leaf the closure
    /// answers `Some((reason, argv))`, materialize takes the plain-shell
    /// branch with `argv` as the shell, as if the provider account read had
    /// been refused.
    #[cfg(test)]
    pub(crate) fn set_test_account_refusal(
        &mut self,
        refusal: impl FnMut(u32) -> Option<(String, Vec<String>)> + 'static,
    ) {
        self.test_account_refusal = Some(Box::new(refusal));
    }

    #[cfg(test)]
    pub(crate) fn set_test_argv_spawn(
        &mut self,
        effect: impl FnMut(&mut Panes, &[String], Option<&std::path::Path>, Rect) -> Result<u32>
        + 'static,
    ) {
        self.test_argv_spawn = Some(Box::new(effect));
    }

    /// Attach a fresh recording ring to a just-spawned pane when replay is on.
    fn maybe_record(&mut self, id: u32, rows: u16, cols: u16) {
        if let Some(cfg) = &self.replay_cfg
            && let Some(pane) = self.table.get_mut(&id)
        {
            pane.enable_recording(crate::replay::Recording::from_config(cfg, rows, cols));
        }
    }

    /// Mark an existing pane as a filtered corner stream and clear any
    /// per-pane byte recording that cannot reproduce its parser boundaries.
    pub(crate) fn enter_corner_role(&mut self, id: u32) {
        if let Some(pane) = self.table.get_mut(&id) {
            pane.enter_corner_role();
        }
    }

    /// Spawn one shell pane in `cwd`, sized to `center`; returns its id.
    pub(crate) fn spawn(
        &mut self,
        cfg: &thegn_core::config::Config,
        cwd: Option<&std::path::Path>,
        center: Rect,
    ) -> Result<u32> {
        if self.remote_server_selected() {
            let worktree = cwd.ok_or_else(|| {
                anyhow::anyhow!("a shell on the remote server needs a worktree to open in")
            })?;
            return self.spawn_server_launch("shell", worktree, center, None, None);
        }
        let (cmd, args) = cached_pane_shell_argv_or_default(cfg);
        let mut argv = vec![cmd];
        argv.extend(args);
        self.spawn_argv(&argv, cwd, center)
    }

    /// Whether new panes open on a selected remote server rather than here.
    pub(crate) fn remote_server_selected(&self) -> bool {
        self.control_addr.is_some()
    }

    /// Open a resolved launch: `launch.open` for one the remote server
    /// resolves (`LaunchSpec::for_server`), the local chokepoint otherwise.
    pub(crate) fn spawn_spec(
        &mut self,
        spec: &crate::agent::LaunchSpec,
        cwd: Option<&std::path::Path>,
        root: Option<&std::path::Path>,
        center: Rect,
    ) -> Result<u32> {
        if let Some(id) = spec.server_launch_id() {
            let worktree = spec.cwd.as_deref().unwrap_or(std::path::Path::new(""));
            return self.spawn_server_launch(id, worktree, center, None, None);
        }
        self.spawn_argv_env_in_with_secret(
            &spec.argv,
            cwd,
            root,
            &spec.env,
            spec.secret_env_file.clone(),
            center,
        )
    }

    /// Open launch-catalog entry `id` in the server's `worktree`, or reattach
    /// `attach` with that launch as its fallback. No argv, environment, secret
    /// path or parent session of this machine is involved, and there is no
    /// in-process fallback: a refusal is the pane's error.
    fn spawn_server_launch(
        &mut self,
        id: &str,
        worktree: &std::path::Path,
        center: Rect,
        attach: Option<String>,
        label: Option<&str>,
    ) -> Result<u32> {
        anyhow::ensure!(
            !worktree.as_os_str().is_empty(),
            "a pane on the remote server needs a worktree"
        );
        self.spawn_daemon_backed_with_secret(
            &[],
            None,
            Some(worktree),
            &[],
            center,
            attach,
            label,
            None,
            Some(id),
        )
    }

    /// Spawn a specific argv in `cwd`, sized to `center`; returns its id.
    pub(crate) fn spawn_argv(
        &mut self,
        argv: &[String],
        cwd: Option<&std::path::Path>,
        center: Rect,
    ) -> Result<u32> {
        self.spawn_argv_env(argv, cwd, &[], center)
    }

    /// As [`Panes::spawn_argv`], but injects `env` into the child — used for
    /// agent panes that expect `THEGN_WORKTREE`/`THEGN_BRANCH` and for
    /// per-program env on pinned programs.
    ///
    /// The single spawn chokepoint for local panes: with `[daemon] enabled`
    /// the pane routes through the pane daemon (surviving UI exit); a daemon
    /// route that cannot be constructed or reached falls back to an
    /// in-process PTY, synchronously or asynchronously via
    /// `PaneEvent::DaemonOpenFailed`.
    pub(crate) fn spawn_argv_env(
        &mut self,
        argv: &[String],
        cwd: Option<&std::path::Path>,
        env: &[(String, String)],
        center: Rect,
    ) -> Result<u32> {
        self.spawn_argv_env_in(argv, cwd, cwd, env, center)
    }

    /// As [`Panes::spawn_argv_env`] with the owning worktree ROOT given
    /// explicitly. Cross-process cleanup admission (THE-728) is keyed on the
    /// root: non-blocking, held only for the open itself. A bare cwd is only
    /// treated as its own root.
    pub(crate) fn spawn_argv_env_in(
        &mut self,
        argv: &[String],
        cwd: Option<&std::path::Path>,
        root: Option<&std::path::Path>,
        env: &[(String, String)],
        center: Rect,
    ) -> Result<u32> {
        self.spawn_argv_env_in_with_secret(argv, cwd, root, env, None, center)
    }

    pub(crate) fn spawn_argv_env_in_with_secret(
        &mut self,
        argv: &[String],
        cwd: Option<&std::path::Path>,
        root: Option<&std::path::Path>,
        env: &[(String, String)],
        secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
        center: Rect,
    ) -> Result<u32> {
        // This argv was resolved with this machine's config and environment:
        // it must neither reach the server nor open here as if it had.
        anyhow::ensure!(
            !self.remote_server_selected(),
            "commands resolved on this machine cannot open on the remote server; \
             open a shell or a configured agent instead"
        );
        let _phase = self.active_request_id.map_or_else(
            || crate::perf_timing::LaunchPhase::start("pane.host_spawn_and_session_schedule"),
            |request_id| {
                crate::perf_timing::LaunchPhase::start_for(
                    request_id,
                    "pane.host_spawn_and_session_schedule",
                )
            },
        );
        #[cfg(test)]
        if let Some(mut spawn) = self.test_argv_spawn.take() {
            let argv = strip_git_scrub_prefix(argv).unwrap_or(argv);
            let result = spawn(self, argv, cwd, center);
            self.test_argv_spawn = Some(spawn);
            return result;
        }
        let (argv, env, _admission) = admit_scrubbed_open(argv, env, root)?;
        if self.daemon_cfg.is_some() {
            if let Some(request_id) = self.active_request_id {
                crate::perf_timing::pane_request_phase(request_id, "pane_spawn_transport", None);
            }
            match self.spawn_daemon_backed_with_secret(
                argv,
                cwd,
                root,
                &env,
                center,
                None,
                None,
                secret_env_file.clone(),
                None,
            ) {
                Ok(id) => return Ok(id),
                Err(e) => {
                    let line = spawn_failure_line(&e);
                    tracing::warn!(
                        target: "thegn::daemon",
                        "daemon-backed spawn unavailable; using in-process PTY: {line}"
                    );
                    let worktree = root.or(cwd).map(|path| path.to_string_lossy().into_owned());
                    note_daemon_spawn_fallback(
                        &DAEMON_FALLBACK_NOTED,
                        worktree.as_deref().unwrap_or(""),
                        &format!("{e:#}"),
                    );
                }
            }
        }
        self.spawn_in_process(argv, cwd, &env, secret_env_file, center)
    }

    /// As [`Panes::spawn_argv_env`], but ALWAYS in-process — never
    /// daemon-routed. For ephemeral chrome panes (pins, the tool drawer, the
    /// corner overlay): they belong to no tab's persisted center tree, so a
    /// daemon session backing one would outlive the UI as an orphan lease
    /// nobody ever reattaches.
    pub(crate) fn spawn_argv_env_local(
        &mut self,
        argv: &[String],
        cwd: Option<&std::path::Path>,
        env: &[(String, String)],
        center: Rect,
    ) -> Result<u32> {
        let (argv, env, _admission) = admit_scrubbed_open(argv, env, cwd)?;
        self.spawn_in_process(argv, cwd, &env, None, center)
    }

    /// The in-process PTY spawn shared by the chokepoint's fallback and the
    /// ephemeral-local path.
    fn spawn_in_process(
        &mut self,
        argv: &[String],
        cwd: Option<&std::path::Path>,
        env: &[(String, String)],
        secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
        center: Rect,
    ) -> Result<u32> {
        let id = self.next_id;
        self.next_id += 1;
        self.spawn_in_process_as(id, argv, cwd, env, secret_env_file, center)
    }

    fn spawn_in_process_as(
        &mut self,
        id: u32,
        argv: &[String],
        cwd: Option<&std::path::Path>,
        env: &[(String, String)],
        secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
        center: Rect,
    ) -> Result<u32> {
        let pane = PtyPane::spawn_with_env_and_secret(
            id,
            argv,
            cwd,
            env,
            center.rows.max(1) as u16,
            center.cols.max(1) as u16,
            self.tx.clone(),
            self.waker.clone(),
            secret_env_file,
        )?;
        self.table.insert(id, pane);
        self.spawn_times.insert(id, std::time::Instant::now());
        self.mark_launch_start(id);
        self.maybe_record(id, center.rows.max(1) as u16, center.cols.max(1) as u16);
        Ok(id)
    }

    /// Replace a fresh daemon pane whose daemon was unreachable with an
    /// in-process PTY under the same id. On spawn failure, the old pane remains.
    pub(crate) fn respawn_in_process_after_daemon_failure(&mut self, id: u32) -> Result<String> {
        let (rows, cols, spec) = {
            let pane = self
                .table
                .get_mut(&id)
                .ok_or_else(|| anyhow::anyhow!("pane {id} is gone"))?;
            let spec = pane
                .take_in_process_fallback()
                .ok_or_else(|| anyhow::anyhow!("pane {id} has no in-process fallback"))?;
            let (rows, cols) = pane.size();
            (rows, cols, spec)
        };
        let worktree = spec.worktree.clone();
        let root = (!worktree.is_empty()).then(|| std::path::Path::new(&worktree));
        let _admission = match crate::worktree_admission::admit_pane_open(root) {
            Ok(admission) => admission,
            Err(error) => {
                if let Some(old) = self.table.get_mut(&id) {
                    old.set_in_process_fallback(Some(spec));
                }
                return Err(anyhow::Error::msg(error));
            }
        };
        let result = self.spawn_in_process_as(
            id,
            &spec.argv,
            spec.cwd.as_deref(),
            &spec.env,
            spec.secret_env_file.clone(),
            Rect {
                x: 0,
                y: 0,
                cols: cols as usize,
                rows: rows as usize,
            },
        );
        match result {
            Ok(_) => Ok(worktree),
            Err(error) => {
                if let Some(old) = self.table.get_mut(&id) {
                    old.set_in_process_fallback(Some(spec));
                }
                Err(error)
            }
        }
    }

    /// Spawn a pane owned by the pane daemon: a `Stream` pane whose source
    /// lazily ensures the daemon inside the relay task (never blocking the
    /// event loop), opening a fresh session — or, with `attach`, warm-
    /// reattaching a persisted one (snapshot + live deltas), with the fresh
    /// spec as the reconnect ladder's fallback. `label` overrides the argv-
    /// derived program name when the caller knows better what the pane runs
    /// (attach-on-open labels the pane with the AGENT the daemon recorded at
    /// open, not the fallback shell the spec's argv names).
    #[allow(clippy::too_many_arguments)] // admission root joined the existing spawn inputs
    pub(crate) fn spawn_daemon_backed(
        &mut self,
        argv: &[String],
        cwd: Option<&std::path::Path>,
        admission_root: Option<&std::path::Path>,
        env: &[(String, String)],
        center: Rect,
        attach: Option<String>,
        label: Option<&str>,
    ) -> Result<u32> {
        self.spawn_daemon_backed_with_secret(
            argv,
            cwd,
            admission_root,
            env,
            center,
            attach,
            label,
            None,
            None,
        )
    }

    /// `server_launch` names the catalog entry a selected remote server
    /// resolves. With a server selected, an attach without one falls back to
    /// the server's own shell and a fresh open without one is refused.
    #[allow(clippy::too_many_arguments)]
    fn spawn_daemon_backed_with_secret(
        &mut self,
        argv: &[String],
        cwd: Option<&std::path::Path>,
        admission_root: Option<&std::path::Path>,
        env: &[(String, String)],
        center: Rect,
        attach: Option<String>,
        label: Option<&str>,
        secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
        server_launch: Option<&str>,
    ) -> Result<u32> {
        #[cfg(test)]
        if self.test_daemon_spawn.is_some() {
            self.test_daemon_spawn_log
                .push((argv.to_vec(), env.to_vec()));
            let mut effect = self
                .test_daemon_spawn
                .take()
                .expect("test daemon spawn effect disappeared");
            let result = effect(self, attach.as_deref());
            self.test_daemon_spawn = Some(effect);
            return result;
        }
        let server_launch = match server_launch {
            None if self.remote_server_selected() => {
                anyhow::ensure!(
                    attach.is_some(),
                    "a remote server opens only its own configured launches"
                );
                Some("shell")
            }
            other => other,
        };
        // A server launch carries only the server's worktree path; whatever the
        // caller resolved here is dropped, and local cleanup admission does not
        // apply to a path on another machine.
        let (argv, cwd, admission_root, env, secret_env_file) = if server_launch.is_some() {
            let none: (&[String], &[(String, String)]) = (&[], &[]);
            (none.0, admission_root.or(cwd), None, none.1, None)
        } else {
            (argv, cwd, admission_root, env, secret_env_file)
        };
        let dcfg = self
            .daemon_cfg
            .clone()
            .ok_or_else(|| anyhow::anyhow!("[daemon] not enabled"))?;
        let rt = self
            .rt
            .clone()
            .ok_or_else(|| anyhow::anyhow!("daemon panes need a tokio runtime handle"))?;
        debug_assert!(
            !argv.iter().any(|a| a == "--die-with-parent"),
            "daemon-routed pane argv carries --die-with-parent: {argv:?}"
        );
        // A daemon session is *supposed* to outlive the forking thread, and
        // `--die-with-parent` is `PR_SET_PDEATHSIG` keyed to exactly that
        // thread — the combination silently reaps a backgrounded shell (the
        // "my terminal started over after I switched away" bug). The spec
        // builders gate the flag on `daemon_persistent`; anything reaching
        // here with it set resolved its spec through the wrong builder.
        if argv.iter().any(|a| a == "--die-with-parent") {
            tracing::warn!(
                target: "thegn::daemon",
                program = %crate::pane::program_name(argv),
                "daemon-routed pane still carries --die-with-parent; its shell \
                 may be reaped in the background (spec resolved without \
                 daemon_persistent)"
            );
        }
        let rows = center.rows.max(1) as u16;
        let cols = center.cols.max(1) as u16;
        let cwd_s = cwd.map(|p| p.to_string_lossy().into_owned());
        let spec = thegn_svc::provider::ExecSpec {
            argv: argv.to_vec(),
            tty: true,
            cols,
            rows,
            env: env.to_vec(),
            cwd: cwd_s.clone(),
        };
        let is_fresh = attach.is_none();
        let open = match attach {
            Some(session) => crate::pane::ExecOpen::Attach {
                session,
                cols,
                rows,
                fallback: crate::pane::ExecFallback::Prepared(spec),
            },
            None => crate::pane::ExecOpen::Open(spec),
        };
        let source = std::sync::Arc::new(crate::daemon::client::LazyDaemonSource {
            cfg: dcfg,
            control_addr: self.control_addr.clone(),
            worktree: cwd_s.clone(),
            pane_request_id: self
                .active_request_id
                .map(crate::perf_timing::PaneRequestId::value),
            admission_root: admission_root.map(std::path::Path::to_path_buf),
            secret_env_file_path: secret_env_file
                .as_ref()
                .map(|owner| owner.path().to_string_lossy().into_owned()),
            secret_env_file: secret_env_file.clone(),
            server_launch: server_launch.map(str::to_string),
            // Fresh cell per pane: this pane's emulator is empty, so its first
            // attach takes the scrollback tail even if another pane in this
            // process already attached the same session.
            attached_once: Default::default(),
            gap_streak: Default::default(),
            last_client: Default::default(),
            // Unique per pane: a shared id lets one pane's attach evict
            // another's stream on the same daemon session.
            client_id: crate::daemon::client::pane_client_id(),
        });
        let id = self.next_id;
        self.next_id += 1;
        let local_fallback = is_fresh && server_launch.is_none();
        let fallback_spec = local_fallback.then(|| crate::pane::InProcessSpawn {
            argv: argv.to_vec(),
            cwd: cwd.map(std::path::Path::to_path_buf),
            env: env.to_vec(),
            secret_env_file: secret_env_file.clone(),
            worktree: admission_root
                .or(cwd)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
        });
        let mut pane = PtyPane::spawn_stream_with_secret(
            id,
            source,
            "daemon".to_string(),
            cwd_s.unwrap_or_else(|| "local".to_string()),
            open,
            label
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| match server_launch {
                    Some("shell") => "sh".to_string(),
                    Some(id) => id.split_once(':').map_or(id, |(_, name)| name).to_string(),
                    None => crate::pane::program_name(argv),
                }),
            rows,
            cols,
            self.tx.clone(),
            self.waker.clone(),
            &rt,
            self.active_request_id,
            secret_env_file,
        );
        pane.set_in_process_fallback(fallback_spec);
        self.table.insert(id, pane);
        self.spawn_times.insert(id, std::time::Instant::now());
        self.mark_launch_start(id);
        self.maybe_record(id, rows, cols);
        Ok(id)
    }

    /// Spawn a native provider-exec (`Stream`) pane — the CLI-free interactive
    /// pane backed by a managed sandbox's exec API. `provider` + `sandbox_id`
    /// identify the sandbox; `open` is a fresh exec or a reattach. The relay task
    /// surfaces a connect/exec failure as an error husk + non-zero exit, so the
    /// caller's fallback path can take over. Needs a runtime handle.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_native(
        &mut self,
        provider: thegn_svc::provider::Provider,
        provider_name: String,
        sandbox_id: String,
        open: crate::pane::ExecOpen,
        program: String,
        center: Rect,
    ) -> Result<u32> {
        let rt = self
            .rt
            .clone()
            .ok_or_else(|| anyhow::anyhow!("native exec needs a tokio runtime handle"))?;
        let id = self.next_id;
        self.next_id += 1;
        let source = std::sync::Arc::new(crate::pane_source::ProviderSource {
            provider,
            provider_name: provider_name.clone(),
            sandbox_id: sandbox_id.clone(),
        });
        let pane = PtyPane::spawn_stream(
            id,
            source,
            provider_name,
            sandbox_id,
            open,
            program,
            center.rows.max(1) as u16,
            center.cols.max(1) as u16,
            self.tx.clone(),
            self.waker.clone(),
            &rt,
            self.active_request_id,
        );
        self.table.insert(id, pane);
        self.spawn_times.insert(id, std::time::Instant::now());
        self.mark_launch_start(id);
        self.maybe_record(id, center.rows.max(1) as u16, center.cols.max(1) as u16);
        Ok(id)
    }

    /// Open a CLI-free `Stream` pane from a resolved [`crate::agent::NativeShell`]:
    /// a fresh login shell (or agent exec) inside the sandbox. `session` (when
    /// set) reattaches a persisted provider session instead — replaying its
    /// scrollback. `program` labels the pane (`PtyPane::program`): the agent's
    /// command stem for agent execs, `"sh"` for a plain shell — it keys
    /// per-program keybind overlays and the activity output signal's shell
    /// exclusion, so an agent pane must not be mislabeled as an idle shell.
    pub(crate) fn spawn_native_shell(
        &mut self,
        n: crate::agent::NativeShell,
        session: Option<String>,
        program: String,
        center: Rect,
    ) -> Result<u32> {
        let cols = center.cols.max(1) as u16;
        let rows = center.rows.max(1) as u16;
        let open = match session {
            // Carry a fresh-open spec as the fallback: if this reattach hits a dead
            // session (didn't survive a restart / the sandbox was suspended), the
            // relay's reconnect loop re-opens a fresh shell instead of flapping on
            // the corpse.
            Some(session) => crate::pane::ExecOpen::Attach {
                session,
                cols,
                rows,
                fallback: crate::pane::ExecFallback::Prepared(n.open_spec(cols, rows)),
            },
            None => crate::pane::ExecOpen::Open(n.open_spec(cols, rows)),
        };
        self.spawn_native(
            n.provider,
            n.provider_name,
            n.sandbox_id,
            open,
            program,
            center,
        )
    }

    /// How long the pane has been alive. `None` if the id is unknown.
    /// Used by the crash debounce: exits within 5s of spawn are fast-crashes.
    pub(crate) fn pane_age(&self, id: u32) -> Option<std::time::Duration> {
        self.spawn_times.get(&id).map(|t| t.elapsed())
    }

    #[cfg(test)]
    pub(crate) fn set_spawn_time_for_test(&mut self, id: u32, at: std::time::Instant) {
        self.spawn_times.insert(id, at);
    }

    /// Remove the spawn-time entry for a pane that has exited.
    pub(crate) fn forget_spawn_time(&mut self, id: u32) {
        self.spawn_times.remove(&id);
        self.launch_started_at.remove(&id);
    }

    fn mark_launch_start(&mut self, id: u32) {
        if crate::perf::enabled() {
            self.launch_started_at.insert(id, std::time::Instant::now());
        }
    }

    pub(crate) fn record_first_output_proxy(&mut self, id: u32) {
        if let Some(started) = self.launch_started_at.remove(&id) {
            tracing::info!(
                target: "thegn::perf",
                phase = "pane.first_output_proxy",
                duration_us = started.elapsed().as_micros() as u64,
                "pane launch readiness proxy"
            );
        }
    }

    /// Release per-pane bookkeeping when an explicit close or process exit
    /// removes the pane from the live table.
    pub(crate) fn forget_pane_metadata(&mut self, id: u32) {
        self.forget_spawn_time(id);
        // A pane closed before its first output never reaches
        // `record_first_output_proxy`, so its readiness stamp is retired here.
        self.launch_started_at.remove(&id);
        self.editor_files.remove(&id);
        self.dispatch_panes.remove(&id);
        self.spawn_progress.remove(&id);
    }

    /// Retire pending spawn trackers owned by a closed tab and rekey later
    /// tabs after the session's vector removal. Leaf IDs are not globally
    /// unique before materialization, so the owning group and tab are required.
    pub(crate) fn on_tab_closed(&mut self, group: &str, tab: usize) {
        let pending = std::mem::take(&mut self.spawn_pending);
        for ((owner, index, leaf), progress) in pending {
            if owner == group && index == tab {
                continue;
            }
            let index = if owner == group && index > tab {
                index - 1
            } else {
                index
            };
            self.spawn_pending.insert((owner, index, leaf), progress);
        }
    }

    /// Remove a pane from the table as an **incidental drop** (resident-pool
    /// park/evict), not an explicit user close: mark it detach-on-drop first so
    /// a daemon-backed pane's server-side session KEEPS RUNNING (the daemon owns
    /// it; the next visit warm-reattaches via `pane_sessions`) instead of being
    /// killed on drop. `set_detach_on_drop` is a no-op for plain in-process PTY
    /// panes (they have no daemon session), so those still die on drop as before
    /// — exactly right: only daemon-backed shells are meant to survive.
    ///
    /// Contrast the explicit-close paths (close pane/tab, worktree/workspace
    /// delete), which drop with the kill-on-drop default so a closed pane can't
    /// leak a live session into a relay lease.
    pub(crate) fn detach_pane(&mut self, id: u32) {
        if let Some(p) = self.table.get(&id) {
            p.set_detach_on_drop(true);
            if p.is_daemon_backed() {
                tracing::debug!(
                    target: "thegn::daemon",
                    pane = id,
                    "detaching daemon pane on incidental drop (session kept alive for reattach)"
                );
            }
        }
        self.table.remove(&id);
        self.forget_pane_metadata(id);
    }

    /// Undo a materialize batch that did not complete (THE-2004): detach the
    /// panes that reattached a pre-existing session, kill and reap the freshly
    /// opened ones, per `materialize_rollback_plan`.
    fn rollback_materialize(
        &mut self,
        spawned: &std::collections::HashMap<u32, u32>,
        reattached: &std::collections::HashSet<u32>,
    ) {
        let (detach, kill) = materialize_rollback_plan(spawned, reattached);
        for id in detach {
            self.detach_pane(id);
        }
        for id in kill {
            self.table.remove(&id);
            self.forget_pane_metadata(id);
        }
    }

    /// Reserve `n` fresh, never-reused pane ids and return the first. Used to
    /// remap a cold-resurrected workspace's persisted tree ids onto a disjoint
    /// range so they cannot collide with the live panes of other resident
    /// workspaces — which, unlike before, we no longer reap on a workspace
    /// switch. The reserved ids are placeholders: `materialize_with_specs`
    /// materializes real panes under those same ids.
    pub(crate) fn reserve_ids(&mut self, n: u32) -> u32 {
        let base = self.next_id;
        self.next_id += n;
        base
    }

    /// The leaves of `tab.center` not yet backed by live panes — the targets
    /// a spec-resolution pass must cover before `materialize_with_specs`.
    /// Held leaves are not targets.
    pub(crate) fn missing_leaves(&self, tab: &crate::session::Tab) -> Vec<u32> {
        tab.center
            .pane_ids()
            .into_iter()
            .filter(|id| !self.table.contains_key(id) && !self.held_leaves.contains(id))
            .collect()
    }

    /// True when the tab already has ≥1 live pane — i.e. materializing its
    /// missing leaves is a split/add, not a full (re)bring-up. Used to keep the
    /// fullscreen loading splash off an instant split: the sandbox is already up,
    /// so the new leaf just forks a shell and fills in without a takeover.
    pub(crate) fn tab_has_live_pane(&self, tab: &crate::session::Tab) -> bool {
        tab.center
            .pane_ids()
            .iter()
            .any(|id| self.table.contains_key(id))
    }

    /// Finish materialization with pre-resolved launch specs: spawn a pane per
    /// missing leaf under that leaf's existing id. Spec
    /// resolution (sandbox ensure, DB lookups — potentially SLOW: a wedged
    /// podman pulls an image) happens off-thread via the loop's spec channel;
    /// this half is openpty+exec only, safe on the loop. `worktree` is the
    /// owning group's dir (tabs spawn their shells there). `routes`
    /// is each leaf's provider launch decision (ssh / native exec / neither),
    /// resolved off-thread with the specs (`crate::provider_route`): it reads
    /// the state DB and may wait on the keyring or `ssh-keygen`, so this loop
    /// must not make it.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn materialize_with_specs(
        &mut self,
        cfg: &thegn_core::config::Config,
        tab: &mut crate::session::Tab,
        worktree: &str,
        specs: &[(u32, crate::agent::LaunchSpec)],
        center: Rect,
        attach: &[(u32, crate::handlers::worktree_attach::AttachTarget)],
        routes: crate::provider_route::ProviderPaneRoutes,
    ) -> Result<()> {
        self.materialize_with_specs_keyed(cfg, tab, None, worktree, specs, center, attach, routes)
    }

    /// `materialize_with_specs` for a tab whose `(group, tab index)`
    /// key is known: the spawn-progress trackers the materialize kick seeded
    /// under that key are re-keyed to the forked panes. Without a key (tests,
    /// direct spawns) only fresh shell panes get a tracker born at the fork.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn materialize_with_specs_keyed(
        &mut self,
        cfg: &thegn_core::config::Config,
        tab: &mut crate::session::Tab,
        tab_key: Option<&(String, usize)>,
        worktree: &str,
        specs: &[(u32, crate::agent::LaunchSpec)],
        center: Rect,
        attach: &[(u32, crate::handlers::worktree_attach::AttachTarget)],
        mut routes: crate::provider_route::ProviderPaneRoutes,
    ) -> Result<()> {
        let worktree_missing = !worktree.is_empty() && !std::path::Path::new(worktree).is_dir();
        if worktree_missing {
            tracing::warn!(
                target: "thegn::startup",
                "selected worktree directory is unavailable; falling back to home directory"
            );
        }
        let cwd = materialize_fallback_cwd(
            worktree,
            std::env::current_dir().ok(),
            std::env::var_os("HOME").map(std::path::PathBuf::from),
        );

        let spawn_t0 = std::time::Instant::now();
        let mut map = std::collections::HashMap::new();
        // Panes in `map` that reattached a pre-existing session rather than
        // opening a fresh one: a rollback detaches these instead of killing.
        let mut reattached: std::collections::HashSet<u32> = std::collections::HashSet::new();
        // A leaf explicitly closed while its spec batch was in flight is no
        // longer in the tree: spawning for its departed id would orphan the
        // fresh pane (the identity binding below would find no leaf to attach it to).
        let leaves: std::collections::HashSet<u32> = tab.center.pane_ids().into_iter().collect();
        let spawn_phase = tab_key.and(self.active_request_id).map_or_else(
            || crate::perf_timing::LaunchPhase::start("pane.materialize_host_spawn_batch"),
            |request_id| {
                crate::perf_timing::LaunchPhase::start_for(
                    request_id,
                    "pane.materialize_host_spawn_batch",
                )
            },
        );
        let batch_request_id = self.active_request_id;
        for (old, spec) in specs {
            self.active_request_id = self.leaf_request_ids.get(old).copied().or(batch_request_id);
            if !leaves.contains(old) {
                tracing::debug!(
                    target: "thegn::startup",
                    leaf = old,
                    "materialize spec for a departed leaf; skipping"
                );
                continue;
            }
            if self.table.contains_key(old) || map.contains_key(old) {
                continue; // raced a direct spawn; keep the live pane
            }
            // The selected remote server resolves this leaf: reattach the
            // session it already has, else `launch.open`. Local admission,
            // provider routes and in-process fallbacks do not apply to it.
            if let Some(id) = spec.server_launch_id() {
                let persisted = tab
                    .pane_sessions
                    .get(old)
                    .filter(|s| s.provider == "daemon")
                    .map(|ps| ps.session.clone());
                let target = attach
                    .iter()
                    .find(|(leaf, _)| leaf == old)
                    .map(|(_, target)| target)
                    .filter(|_| persisted.is_none());
                let session = persisted.or_else(|| target.map(|t| t.session.clone()));
                let label = target.map(|t| t.program.as_str());
                let warm = session.is_some();
                let root = spec.cwd.as_deref().unwrap_or(std::path::Path::new(""));
                match self.spawn_for_leaf(*old, |panes| {
                    panes.spawn_server_launch(id, root, center, session, label)
                }) {
                    Ok(fresh) => {
                        if warm {
                            // No relaunch command: the recorded one was read
                            // from this machine's process table.
                            if let Some(pane) = self.table.get_mut(&fresh) {
                                pane.set_fallback_restore(
                                    tab.pane_scrollback.get(old).cloned(),
                                    None,
                                );
                            }
                            reattached.insert(fresh);
                        }
                        map.insert(*old, fresh);
                        continue;
                    }
                    Err(e) => {
                        self.rollback_materialize(&map, &reattached);
                        return Err(e);
                    }
                }
            }
            // Pane-daemon warm-reattach: a persisted `provider = "daemon"`
            // session means this leaf's process may still be alive in the pane
            // daemon — reattach it (snapshot + live deltas) instead of spawning
            // fresh. The spec's argv rides along as the reconnect fallback, so
            // a reaped/expired session degrades to a fresh daemon shell.
            //
            // Attach-on-open (THE-85) extends the same branch: a leaf with no
            // persisted record may carry a LIVE agent-session assignment for
            // this worktree (`worktree_attach::plan`), which attaches through
            // the identical `ExecOpen::Attach` contract. The pane is labeled
            // with the agent the daemon recorded at open, not the fallback
            // shell the spec's argv names.
            if self.daemon_cfg.is_some() {
                let persisted = tab
                    .pane_sessions
                    .get(old)
                    .filter(|s| s.provider == "daemon")
                    .map(|ps| ps.session.clone());
                let attach_target = attach.iter().find(|(leaf, _)| leaf == old);
                let session = persisted
                    .clone()
                    .or_else(|| attach_target.map(|(_, t)| t.session.clone()));
                if let Some(session) = session {
                    let label = if persisted.is_some() {
                        None
                    } else {
                        attach_target.map(|(_, t)| t.program.as_str())
                    };
                    let attach_cwd = spec.cwd.as_deref().or(cwd.as_deref());
                    // The attach's fallback spec can open a fresh shell, so it
                    // takes the same Git scrub and cleanup admission (THE-728)
                    // as every other local pane open. A refusal means no pane
                    // may open in this worktree at all: roll back, no
                    // daemon-fallback notice (the daemon did not fail).
                    let admission_root = if worktree.is_empty() {
                        attach_cwd
                    } else {
                        Some(std::path::Path::new(worktree))
                    };
                    let (argv, env, _admission) =
                        match admit_scrubbed_open(&spec.argv, &spec.env, admission_root) {
                            Ok(admitted) => admitted,
                            Err(e) => {
                                tracing::warn!(
                                    target: "thegn::startup",
                                    leaf = old,
                                    "daemon reattach refused: {}",
                                    spawn_failure_line(&e)
                                );
                                self.rollback_materialize(&map, &reattached);
                                return Err(e);
                            }
                        };
                    match self.spawn_for_leaf(*old, |panes| {
                        panes.spawn_daemon_backed_with_secret(
                            argv,
                            attach_cwd,
                            admission_root,
                            &env,
                            center,
                            Some(session),
                            label,
                            spec.secret_env_file.clone(),
                            None,
                        )
                    }) {
                        Ok(fresh) => {
                            // Stash the restore payload the loop applies if the
                            // reattach turns out to be dead (lease expired / the
                            // daemon restarted — e.g. after a reboot) and the
                            // relay degrades to a fresh session
                            // (`PaneEvent::SessionFallback`): the persisted
                            // scrollback tail + the recorded foreground command.
                            if let Some(p) = self.table.get_mut(&fresh) {
                                p.set_fallback_restore(
                                    tab.pane_scrollback.get(old).cloned(),
                                    tab.pane_cmds
                                        .get(old)
                                        .map(|c| c.display())
                                        .filter(|s| !s.is_empty()),
                                );
                            }
                            reattached.insert(fresh);
                            map.insert(*old, fresh);
                            continue;
                        }
                        Err(e) => {
                            tracing::warn!(
                                target: "thegn::startup",
                                "daemon reattach failed, falling back: {}",
                                spawn_failure_line(&e)
                            );
                            note_daemon_fallback(
                                &DAEMON_FALLBACK_NOTED,
                                DaemonFallback::Reattach,
                                worktree,
                                &e,
                            );
                        }
                    }
                }
            }
            // Provider route: SSH-over-WSS, native provider exec, or neither
            // (the leaf opens through its launch spec below). Resolving it
            // reads the state database, may wait on the keyring and can run
            // `ssh-keygen`, so the spec worker made the decision and this loop
            // only schedules it (`crate::provider_route`).
            let route = routes.take(*old);
            #[cfg(test)]
            let (route, test_shell_argv) =
                match self.test_account_refusal.as_mut().and_then(|f| f(*old)) {
                    Some((reason, argv)) => (
                        crate::provider_route::ProviderPaneRoute::PlainShell { reason },
                        Some(argv),
                    ),
                    None => (route, None),
                };
            let route = match route {
                // SSH-over-WSS (`connect = "ssh"`): a LOCAL `ssh` client
                // tunneled over the `sprite-proxy` ProxyCommand — ssh owns the
                // PTY (no hand-rolled WSS relay). A normal local PTY pane.
                crate::provider_route::ProviderPaneRoute::Ssh { argv, fallback } => {
                    match self.spawn_for_leaf(*old, |panes| {
                        panes.spawn_argv_env(&argv, cwd.as_deref(), &[], center)
                    }) {
                        Ok(fresh) => {
                            map.insert(*old, fresh);
                            continue;
                        }
                        Err(e) => {
                            tracing::warn!(target: "thegn::startup", "ssh-over-wss spawn failed, falling back: {}", spawn_failure_line(&e));
                            note_daemon_fallback(
                                &DAEMON_FALLBACK_NOTED,
                                DaemonFallback::SshOverWss,
                                worktree,
                                &e,
                            );
                            *fallback
                        }
                    }
                }
                route => route,
            };
            let native = match route {
                // Native provider exec (CLI-free): attach the leaf over the
                // provider's WSS exec, running the worktree's remembered agent
                // or a login shell. A persisted session id for this leaf
                // reattaches the live remote session (replays scrollback).
                // The off-thread `launch_spec` still ran (so the sandbox is
                // provisioned); its CLI argv is simply unused on this path.
                crate::provider_route::ProviderPaneRoute::Native { shell, program } => {
                    Some((*shell, program))
                }
                // The provider is cooling down after some pane's failure. A
                // saved session still goes back over its own route: the launch
                // spec would open a second shell beside it.
                crate::provider_route::ProviderPaneRoute::NativeSavedOnly { shell, program } => {
                    let has_saved = native_reattach_session(
                        tab.pane_sessions.get(old),
                        &shell.provider_name,
                        &shell.sandbox_id,
                    )
                    .is_some();
                    has_saved.then_some((*shell, program))
                }
                crate::provider_route::ProviderPaneRoute::PlainShell { reason } => {
                    let notice = format!(
                        "provider pane was not started because its active account could not be read: {reason}; opened a plain shell instead"
                    );
                    let (shell, args) = cached_pane_shell_argv_or_default(cfg);
                    let mut argv = vec![shell];
                    argv.extend(args);
                    #[cfg(test)]
                    if let Some(test_argv) = test_shell_argv {
                        argv = test_argv;
                    }
                    match self.spawn_for_leaf(*old, |panes| {
                        panes.spawn_argv(&argv, cwd.as_deref(), center)
                    }) {
                        Ok(fresh) => {
                            crate::launch_notice::post(worktree, &notice);
                            map.insert(*old, fresh);
                            continue;
                        }
                        Err(e) => {
                            let line = spawn_failure_line(&e);
                            tracing::warn!(target: "thegn::startup", leaf = old, "plain shell after account-read refusal failed to spawn: {line}");
                            // The batch did not complete: roll back like the
                            // final PTY branch (THE-2004) so the caller can
                            // retry the still-unbacked leaves.
                            self.rollback_materialize(&map, &reattached);
                            return Err(e);
                        }
                    }
                }
                crate::provider_route::ProviderPaneRoute::Bridge => None,
                crate::provider_route::ProviderPaneRoute::Ssh { .. } => None,
            };
            if let Some((n, program)) = native {
                let session = native_reattach_session(
                    tab.pane_sessions.get(old),
                    &n.provider_name,
                    &n.sandbox_id,
                );
                let reattach = session.is_some();
                match self.spawn_for_leaf(*old, |panes| {
                    panes.spawn_native_shell(n, session, program, center)
                }) {
                    Ok(fresh) => {
                        if reattach {
                            reattached.insert(fresh);
                        }
                        map.insert(*old, fresh);
                        continue;
                    }
                    Err(e) => {
                        let line = spawn_failure_line(&e);
                        tracing::warn!(target: "thegn::startup", "native exec spawn failed, falling back: {line}");
                        note_daemon_fallback(
                            &DAEMON_FALLBACK_NOTED,
                            DaemonFallback::NativeExec,
                            worktree,
                            &e,
                        );
                    }
                }
            }
            // Restore this leaf's last-known cwd when we have one. Only host
            // panes are honored: a sandbox/remote launch wraps the spawn in a
            // runtime whose `cwd` is the container spec, not a host path, so
            // overriding it would break the launch — those fall back to the
            // worktree root. A recorded dir that no longer exists is ignored.
            let leaf_cwd: Option<std::path::PathBuf> = if spec.backend == "host" {
                tab.pane_cwds
                    .get(old)
                    .map(std::path::PathBuf::from)
                    .filter(|p| p.is_dir())
            } else {
                None
            };
            let spawn_cwd = leaf_cwd
                .as_deref()
                .or(spec.cwd.as_deref())
                .or(cwd.as_deref());
            match self.spawn_for_leaf(*old, |panes| {
                panes.spawn_argv_env_in_with_secret(
                    &spec.argv,
                    spawn_cwd,
                    spawn_cwd,
                    &spec.env,
                    spec.secret_env_file.clone(),
                    center,
                )
            }) {
                Ok(fresh) => {
                    // Repaint this leaf's captured scrollback so the restored pane
                    // shows its recent history before the fresh shell produces new
                    // output. Host panes only: a stream pane replays its scrollback
                    // server-side, and a sandbox pane's host-side tail isn't stored.
                    if spec.backend == "host"
                        && let Some(text) = tab.pane_scrollback.get(old)
                        && let Some(p) = self.table.get_mut(&fresh)
                    {
                        p.repaint_scrollback(text);
                    }
                    // Offer to relaunch the program this leaf was last running.
                    // Host panes only: a sandbox/remote pane's captured command
                    // isn't host-runnable, and its cwd wasn't restored either.
                    if spec.backend == "host"
                        && let Some(cmd) = tab.pane_cmds.get(old)
                    {
                        let line = cmd.display();
                        if !line.is_empty()
                            && let Some(p) = self.table.get_mut(&fresh)
                        {
                            p.set_pending_relaunch(Some(line));
                        }
                    }
                    // A pane lost to an OOM kill keeps its cooldown and, when it was
                    // running an agent with a fixed continue command, queues that
                    // command for the fresh shell. It is typed later, only once the
                    // pane is in the foreground tab (`mem_watch::deliver_relaunches`).
                    crate::mem_watch::carry_over(*old, fresh, spec.backend == "host");
                    map.insert(*old, fresh);
                }
                Err(e) => {
                    let line = spawn_failure_line(&e);
                    tracing::warn!(
                        target: "thegn::startup",
                        leaf = old,
                        backend = %spec.backend,
                        "materialize spawn failed: {line}"
                    );
                    // Roll back the panes this call already spawned for earlier
                    // leaves (THE-2004): the materialization batch did not
                    // complete, so the caller can retry the still-unbacked
                    // leaves. A pane that reattached a pre-existing daemon or
                    // native session is detached (`detach_pane`), so that
                    // session stays alive for the next reattach; a freshly
                    // opened pane takes the explicit-close teardown
                    // (`handlers::close::close_pane`): the kill-on-drop default
                    // terminates and reaps a PTY child off-loop, and kills a
                    // fresh daemon-backed pane's server-side session.
                    self.rollback_materialize(&map, &reattached);
                    return Err(e);
                }
            }
        }
        self.active_request_id = batch_request_id;
        for (old, _) in specs {
            if !leaves.contains(old) || self.table.contains_key(old) {
                self.leaf_request_ids.remove(old);
            }
        }
        spawn_phase.finish();
        tracing::info!(
            target: "thegn::startup",
            spawn_ms = spawn_t0.elapsed().as_millis() as u64,
            panes = map.len(),
            "pty panes spawned"
        );
        // The fork happened: move each spawned leaf's pending tracker (keyed
        // by the missing leaf id) into the pane-keyed map, so the card
        // follows the pane. The leaf id is also the pane id.
        // `started` is kept, so the 30 s bound still counts from the kick.
        // A fresh SHELL pane without a pending tracker (a prewarm fork skipped
        // the kick) still waits for its first prompt as far as the user can
        // tell, so its tracker is born here, kicked at the fork. Reattached
        // sessions never get a card (the prompt is already alive inside
        // them) and program panes (agents, `cat`, ...) never wait for a shell
        // prompt, so both drop any pending tracker. Instant spawns never show
        // the card anyway (the 150 ms grace).
        let fork_now = std::time::Instant::now();
        for (old, fresh) in &map {
            let pending = tab_key
                .and_then(|(group, ti)| self.spawn_pending.remove(&(group.clone(), *ti, *old)));
            if reattached.contains(fresh) {
                continue;
            }
            let shell = specs
                .iter()
                .find(|(leaf, _)| leaf == old)
                .is_none_or(|(_, spec)| crate::spawn_progress::is_shell_launch(&spec.argv));
            if !shell {
                continue;
            }
            let mut tracker = pending.unwrap_or_else(|| SpawnProgress::kicked(fork_now));
            tracker.advance(
                crate::spawn_progress::Phase::WaitingForShellPrompt,
                fork_now,
            );
            self.spawn_progress.insert(*fresh, tracker);
        }
        let old_focus = tab.focused_pane;
        tab.center
            .remap(&mut |old| map.get(&old).copied().unwrap_or(old));
        // Leaves this batch did not spawn (already live, or skipped) keep
        // their ids: focus and focus history on them must survive, or a
        // partial materialize (a split, a retry) yanks focus to the first
        // leaf and forgets where focus should return on close.
        let tree: std::collections::HashSet<u32> = tab.center.pane_ids().into_iter().collect();
        let keep = |old: u32| {
            map.get(&old)
                .copied()
                .or_else(|| tree.contains(&old).then_some(old))
        };
        tab.remap_focus_history(&mut |old| keep(old));
        let next = keep(old_focus)
            .or_else(|| tab.center.pane_ids().first().copied())
            .unwrap_or(0);
        tab.focus_pane(next);
        Ok(())
    }
}

/// Tab indices to pre-warm: the `radius` neighbors on each side of `active`,
/// clamped to `[0, len)` and excluding `active` itself. Pure for unit testing.
fn prewarm_targets(active: usize, len: usize, radius: usize) -> Vec<usize> {
    if len == 0 || radius == 0 {
        return Vec::new();
    }
    let lo = active.saturating_sub(radius);
    let hi = (active + radius).min(len.saturating_sub(1));
    (lo..=hi).filter(|&i| i != active).collect()
}

/// Radius for pre-warming: immediate neighbors only, so we never fork a child
/// per tab on a large session.
const PREWARM_RADIUS: usize = 1;

/// One automatic prewarm request: `(worktree, …, group index, missing leaves,
/// target leaves, is_terminal)` — see [`prewarm_requests`].
pub(crate) type PrewarmRequest = (String, String, usize, Vec<u32>, Vec<u32>, bool);

/// The (group name, worktree path, tab, missing leaf ids) tuples a pre-warm
/// pass should resolve specs for: the tabs adjacent to the active one (within
/// the active worktree) and the neighboring worktrees' active tabs, so first
/// focus of a neighbor is instant. Pure enumeration — the caller requests
/// launch specs off-thread (sandbox ensure can block) and finishes the spawns
/// when they land, exactly like the lazy materialize path. The group name is
/// the routing key (unique per session); the path is the spawn cwd.
/// Pre-warm requests as `(group name, worktree path, tab index, missing leaves,
/// target leaves, is_terminal)`. The target leaves are the stable identity
/// captured with the request; the `is_terminal` flag tells the caller's off-thread spec
/// resolver to build the spec from the terminal's connection (ssh/mosh/local)
/// rather than `launch_spec` over the — empty, for terminals — worktree path.
pub(crate) fn prewarm_requests(
    panes: &Panes,
    session: &mut crate::session::Session,
) -> Vec<PrewarmRequest> {
    let mut out = Vec::new();
    if session.worktrees.is_empty() {
        return out;
    }
    // A mid-loop mutation (a background reap shifting groups) can leave the
    // stored indices out of range; resolve them the way
    // `Session::active_group` / `WorktreeGroup::active_tab` do (clamp to the
    // last) instead of indexing past the end.
    let active = session.active.min(session.worktrees.len() - 1);
    // Sibling tabs within the active worktree.
    let g = &session.worktrees[active];
    let is_term = g.kind == crate::session::GroupKind::Terminal;
    let active_tab = g.active_tab.min(g.tabs.len().saturating_sub(1));
    for ti in prewarm_targets(active_tab, g.tabs.len(), PREWARM_RADIUS) {
        let missing = panes.missing_leaves(&g.tabs[ti]);
        if !missing.is_empty() {
            out.push((
                g.name.clone(),
                g.path.clone(),
                ti,
                missing,
                g.tabs[ti].center.pane_ids(),
                is_term,
            ));
        }
    }
    // Neighboring worktrees: their remembered active tab.
    for gi in prewarm_targets(active, session.worktrees.len(), PREWARM_RADIUS) {
        let g = &mut session.worktrees[gi];
        let at = g.active_tab.min(g.tabs.len().saturating_sub(1));
        g.active_tab = at;
        let is_term = g.kind == crate::session::GroupKind::Terminal;
        if let Some(tab) = g.tabs.get(at) {
            let missing = panes.missing_leaves(tab);
            if !missing.is_empty() {
                out.push((
                    g.name.clone(),
                    g.path.clone(),
                    at,
                    missing,
                    tab.center.pane_ids(),
                    is_term,
                ));
            }
        }
    }
    out
}

/// Resize each pane in `tree` to its CONTENT rect within `center` (inside the
/// 1-cell border ring the framed layout reserves — the PTY must agree with
/// what `compose_pane` paints).
pub(crate) fn relayout(panes: &mut Panes, tree: &crate::center::CenterTree, center: Rect) {
    for (id, _, content) in tree.layout_framed(center) {
        // A degenerate rect means the center is hidden behind a full-screen
        // panel / zoomed zone (`compute_full`/`compute_chrome` collapse it to
        // the mandatory single column). Resizing the PTY to ~1 col makes vt100
        // reflow the shell to one column and spill its content into scrollback,
        // which a later grow-back can't restore — the pane comes back blank.
        // Leave hidden panes at their real size; relayout runs again with a
        // real rect when the panel retracts.
        if content.cols <= 1 || content.rows <= 1 {
            continue;
        }
        if let Some(p) = panes.table.get_mut(&id) {
            let _ = p.resize(content.rows.max(1) as u16, content.cols.max(1) as u16); // best-effort: resize: a failed resize keeps the old size until the next layout pass
        }
    }
}

/// True if any visible pane in `tree` has an emulator whose size no longer
/// matches the content rect it composes into. A geometry change can shrink
/// `center` (bottom drawer, pin strip appearing, panel width, zoom, config
/// reload, an async reservation) without setting `need_relayout`; the render
/// path then composes the pane into the new, smaller rect while its PTY/emulator
/// is still at the old, taller size. `compose_pane` paints only the top
/// `rect.rows` of the grid, so the pane's live tail is clipped off the bottom
/// and — since scrollback bottoms out at the live tail — is unreachable. This
/// detector lets the loop force a `relayout` to snap the drifted pane back.
///
/// Mirrors `relayout`'s degenerate-rect skip: a hidden pane (behind a
/// full-screen panel / zoomed zone, collapsed to ~1 col) is intentionally left
/// at its real size, so it must not count as drift — otherwise it would pin
/// `need_relayout` on every frame.
pub(crate) fn size_drifted(panes: &Panes, tree: &crate::center::CenterTree, center: Rect) -> bool {
    tree.layout_framed(center)
        .into_iter()
        .any(|(id, _, content)| {
            if content.cols <= 1 || content.rows <= 1 {
                return false;
            }
            panes.table.get(&id).is_some_and(|p| {
                let (er, ec) = p.emulator().size();
                let drift = er as usize != content.rows || ec as usize != content.cols;
                if drift {
                    tracing::debug!(
                        target: "thegn::frame",
                        pane = id,
                        emu_rows = er,
                        emu_cols = ec,
                        rect_rows = content.rows,
                        rect_cols = content.cols,
                        "pane size drift — forcing relayout (missing need_relayout upstream)"
                    );
                }
                drift
            })
        })
}

/// Resize every live strip pane to the rect the supervisor apportions it
/// (minus the 1-row header).
pub(crate) fn relayout_strip(
    panes: &mut Panes,
    supervisor: &crate::pins::PinSupervisor,
    strip: Rect,
) {
    for (id, rect) in supervisor.strip_layout(strip) {
        if let Some(p) = panes.table.get_mut(&id) {
            let body_rows = rect.rows.saturating_sub(1).max(1);
            let _ = p.resize(body_rows as u16, rect.cols.max(1) as u16); // best-effort: resize: a failed resize keeps the old size until the next layout pass
        }
    }
}

/// Replace an externally-dead sole center pane with a fresh shell pane without
/// closing the workspace tab. Explicit close-pane/close-worktree actions remove
/// panes from the session before their process exits, so this only handles
/// unexpected PTY child exits (killed shell, missing old child, etc.).
pub(crate) fn replace_single_dead_center_pane(
    tab: &mut crate::session::Tab,
    dead_id: u32,
    fresh_id: u32,
) -> bool {
    let ids = tab.center.pane_ids();
    if ids.as_slice() != [dead_id] {
        return false;
    }

    tab.center = crate::center::CenterTree::Leaf(fresh_id);
    tab.focus_history.retain(|id| *id != dead_id);
    tab.focus_pane(fresh_id);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout;
    use crate::session::{GroupKind, Session, WorktreeGroup};

    #[tokio::test(flavor = "multi_thread")]
    async fn unreachable_daemon_fresh_open_respawns_in_process() {
        let _state = crate::testenv::IsolatedState::new();
        let tmp = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(32);
        let mut panes = Panes::new(tx);
        let mut daemon_cfg = thegn_core::config::Config::default().daemon;
        daemon_cfg.enabled = true;
        daemon_cfg.socket = tmp
            .path()
            .join("missing-parent/missing.sock")
            .display()
            .to_string();
        panes.set_daemon_config(daemon_cfg);
        let center = Rect {
            x: 0,
            y: 0,
            cols: 82,
            rows: 26,
        };
        let id = panes
            .spawn_argv_env_in(
                &["/bin/sh".into()],
                Some(tmp.path()),
                Some(tmp.path()),
                &[],
                center,
            )
            .unwrap();
        assert!(panes.table[&id].is_stream());
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let reason = match event {
            PaneEvent::DaemonOpenFailed(event_id, reason) if event_id == id => reason,
            other => panic!("expected daemon-open failure before any exit, got {other:?}"),
        };
        assert!(reason.contains("pane daemon unreachable"), "{reason}");

        let worktree = panes.respawn_in_process_after_daemon_failure(id).unwrap();
        assert_eq!(worktree, tmp.path().to_string_lossy().into_owned());
        assert!(panes.table.contains_key(&id));
        assert!(!panes.table[&id].is_stream());
        assert!(
            panes
                .table
                .get_mut(&id)
                .unwrap()
                .take_in_process_fallback()
                .is_none()
        );

        let second_id = panes
            .spawn_argv_env_in(
                &["/bin/sh".into()],
                Some(tmp.path()),
                Some(tmp.path()),
                &[],
                center,
            )
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Some(PaneEvent::DaemonOpenFailed(event_id, _)) if event_id == second_id => {
                        break;
                    }
                    Some(PaneEvent::Output(..)) => {}
                    other => panic!("expected second daemon-open failure, got {other:?}"),
                }
            }
        })
        .await
        .unwrap();
        panes
            .respawn_in_process_after_daemon_failure(second_id)
            .unwrap();

        let flags = std::array::from_fn(|_| std::sync::atomic::AtomicBool::new(false));
        assert!(note_daemon_spawn_fallback(
            &flags,
            &worktree,
            "first pane offline",
        ));
        assert!(!note_daemon_spawn_fallback(
            &flags,
            &worktree,
            "second pane offline",
        ));
        assert!(!claim_daemon_fallback_notice(&flags, DaemonFallback::Spawn));
    }

    fn sandbox_spec(backend: thegn_core::sandbox::Backend) -> thegn_core::sandbox::SandboxSpec {
        thegn_core::sandbox::SandboxSpec {
            backend,
            placement: thegn_core::placement::Placement::Local,
            ..Default::default()
        }
    }

    fn pick_terminal_spec(
        sandbox: &thegn_core::config::SandboxConfig,
    ) -> Option<thegn_core::sandbox::SandboxSpec> {
        let backend = thegn_core::sandbox_backend::pick_backend_with_probe(
            sandbox,
            &thegn_core::placement::Placement::Local,
            thegn_core::sandbox_backend::Fallthrough::Chain,
            |_, candidate| match candidate {
                thegn_core::sandbox::Backend::Docker
                | thegn_core::sandbox::Backend::Podman
                | thegn_core::sandbox::Backend::Bwrap => {
                    thegn_core::placement::RuntimeProbe::Present
                }
                _ => thegn_core::placement::RuntimeProbe::Absent,
            },
        )
        .ok()
        .flatten()?;
        Some(sandbox_spec(backend))
    }

    #[test]
    fn stopped_oci_runtime_preflight_is_typed_for_docker_and_podman() {
        for backend in [
            thegn_core::sandbox::Backend::Docker,
            thegn_core::sandbox::Backend::Podman,
        ] {
            let spec = sandbox_spec(backend);
            let error = terminal_backend_preflight_with(&spec, |_| {
                thegn_core::sandbox_backend::LaunchProbe::Unavailable("daemon stopped".into())
            })
            .expect_err("a stopped OCI runtime is unavailable");
            let unavailable = error
                .downcast_ref::<SelectedRuntimeFailed>()
                .expect("runtime failure must be typed for retry");
            assert_eq!(unavailable.backend, backend);
        }
    }

    #[test]
    fn automatic_retry_uses_picker_and_admits_the_fallback() {
        let mut sandbox = thegn_core::config::SandboxConfig {
            backend: thegn_core::config::SandboxBackend::Auto,
            backend_chain: [
                thegn_core::sandbox::Backend::Docker.label().to_string(),
                thegn_core::sandbox::Backend::Podman.label().to_string(),
            ]
            .to_vec(),
            ..Default::default()
        };
        let selected = resolve_shell_with_retry(&mut sandbox, true, pick_terminal_spec, |spec| {
            terminal_backend_preflight_with(spec, |spec| {
                if spec.backend == thegn_core::sandbox::Backend::Docker {
                    thegn_core::sandbox_backend::LaunchProbe::Unavailable("daemon stopped".into())
                } else {
                    thegn_core::sandbox_backend::LaunchProbe::Present
                }
            })
        })
        .expect("the picker finds the next backend")
        .expect("the fallback is selected");
        let prepared = finalize_terminal_shell(selected, false)
            .expect("the home gate accepts the selected retry");
        assert_eq!(prepared.spec.backend, thegn_core::sandbox::Backend::Podman);
        let mut warnings = Vec::new();
        let admission = admit_terminal(
            &sandbox,
            "auto",
            TerminalOutcome::Wrapped(prepared.isolation),
            &mut warnings,
        )
        .expect("the picker fallback satisfies the configured floor");
        assert_eq!(admission.class(), prepared.isolation);
    }

    #[test]
    fn denied_namespace_preflight_is_typed_for_bwrap() {
        let spec = thegn_core::sandbox::SandboxSpec {
            network: thegn_core::config::Network::None,
            ..sandbox_spec(thegn_core::sandbox::Backend::Bwrap)
        };
        let error = terminal_backend_preflight_with(&spec, |spec| {
            assert_eq!(spec.network, thegn_core::config::Network::None);
            thegn_core::sandbox_backend::LaunchProbe::Unavailable("network namespace denied".into())
        })
        .expect_err("denied namespaces make bwrap unavailable");
        let unavailable = error
            .downcast_ref::<SelectedRuntimeFailed>()
            .expect("namespace failure must be typed for retry");
        assert_eq!(unavailable.backend, thegn_core::sandbox::Backend::Bwrap);
        assert!(unavailable.reason.contains("namespace"));
    }

    #[test]
    fn indeterminate_preflight_error_does_not_trigger_retry() {
        let spec = sandbox_spec(thegn_core::sandbox::Backend::Docker);
        let error = terminal_backend_preflight_with(&spec, |_| {
            thegn_core::sandbox_backend::LaunchProbe::Indeterminate("probe timed out".into())
        })
        .expect_err("an indeterminate probe must stop launch preparation");
        assert!(error.downcast_ref::<SelectedRuntimeFailed>().is_none());
        assert!(error.to_string().contains("indeterminate"));
    }

    #[test]
    fn explicit_backend_preflight_does_not_retry() {
        let mut sandbox = thegn_core::config::SandboxConfig {
            backend: thegn_core::config::SandboxBackend::Docker,
            backend_chain: [
                thegn_core::sandbox::Backend::Docker.label().to_string(),
                thegn_core::sandbox::Backend::Bwrap.label().to_string(),
            ]
            .to_vec(),
            ..Default::default()
        };
        let mut resolves = 0;
        let error = resolve_shell_with_retry(
            &mut sandbox,
            false,
            |sandbox| {
                resolves += 1;
                pick_terminal_spec(sandbox)
            },
            |spec| {
                terminal_backend_preflight_with(spec, |_| {
                    thegn_core::sandbox_backend::LaunchProbe::Unavailable("runtime stopped".into())
                })
            },
        )
        .expect_err("explicit backend failure must surface");
        assert!(error.downcast_ref::<SelectedRuntimeFailed>().is_some());
        assert_eq!(resolves, 1);
        assert_eq!(sandbox.backend_chain, ["docker", "bwrap"]);
    }

    #[test]
    fn automatic_retry_does_not_retry_an_untyped_preflight_error() {
        let mut sandbox = thegn_core::config::SandboxConfig {
            backend: thegn_core::config::SandboxBackend::Auto,
            backend_chain: [
                thegn_core::sandbox::Backend::Docker.label().to_string(),
                thegn_core::sandbox::Backend::Bwrap.label().to_string(),
            ]
            .to_vec(),
            ..Default::default()
        };
        let mut resolves = 0;
        let error = resolve_shell_with_retry(
            &mut sandbox,
            true,
            |sandbox| {
                resolves += 1;
                pick_terminal_spec(sandbox)
            },
            |_| Err(anyhow::anyhow!("exec path failed while runtime is healthy")),
        )
        .expect_err("an unrelated preflight error must surface");
        assert!(error.downcast_ref::<SelectedRuntimeFailed>().is_none());
        assert_eq!(resolves, 1);
    }

    #[test]
    fn automatic_retry_exhaustion_stops_after_one_fallback() {
        let mut sandbox = thegn_core::config::SandboxConfig {
            backend: thegn_core::config::SandboxBackend::Auto,
            backend_chain: [
                thegn_core::sandbox::Backend::Docker.label().to_string(),
                thegn_core::sandbox::Backend::Podman.label().to_string(),
                "host".into(),
            ]
            .to_vec(),
            ..Default::default()
        };
        let mut resolves = 0;
        let error = resolve_shell_with_retry(
            &mut sandbox,
            true,
            |sandbox| {
                resolves += 1;
                pick_terminal_spec(sandbox)
            },
            |spec| {
                terminal_backend_preflight_with(spec, |_| {
                    thegn_core::sandbox_backend::LaunchProbe::Unavailable("runtime stopped".into())
                })
            },
        )
        .expect_err("the single retry also failed");
        let unavailable = error
            .downcast_ref::<SelectedRuntimeFailed>()
            .expect("exhaustion preserves typed failure");
        assert_eq!(unavailable.backend, thegn_core::sandbox::Backend::Podman);
        assert_eq!(resolves, 2);
        assert_eq!(
            sandbox.backend_chain,
            [thegn_core::sandbox::Backend::Podman.label(), "host"]
        );
    }

    #[test]
    fn automatic_weaker_fallback_still_obeys_the_isolation_floor() {
        let mut sandbox = thegn_core::config::SandboxConfig {
            backend: thegn_core::config::SandboxBackend::Auto,
            backend_chain: [
                thegn_core::sandbox::Backend::Docker.label().to_string(),
                thegn_core::sandbox::Backend::Bwrap.label().to_string(),
            ]
            .to_vec(),
            isolation_floor: Some(thegn_core::config::IsolationFloor::GuestKernel),
            on_floor_miss: thegn_core::config::OnFloorMiss::Fail,
            ..Default::default()
        };
        let selected = resolve_shell_with_retry(&mut sandbox, true, pick_terminal_spec, |spec| {
            terminal_backend_preflight_with(spec, |spec| {
                if spec.backend == thegn_core::sandbox::Backend::Docker {
                    thegn_core::sandbox_backend::LaunchProbe::Unavailable("runtime stopped".into())
                } else {
                    thegn_core::sandbox_backend::LaunchProbe::Present
                }
            })
        })
        .expect("the fallback is available")
        .expect("fallback is selected");
        let selected = finalize_terminal_shell(selected, false)
            .expect("the home gate still runs on the retry");
        assert_eq!(selected.spec.backend, thegn_core::sandbox::Backend::Bwrap);
        let mut warnings = Vec::new();
        assert!(
            admit_terminal(
                &sandbox,
                "auto",
                TerminalOutcome::Wrapped(selected.isolation),
                &mut warnings,
            )
            .is_err()
        );
    }

    #[test]
    fn local_terminal_nix_daemon_auto_default_is_nixos_only_and_explicit_values_win() {
        fn spec(backend: thegn_core::sandbox::Backend) -> thegn_core::sandbox::SandboxSpec {
            thegn_core::sandbox::SandboxSpec {
                backend,
                placement: thegn_core::placement::Placement::Local,
                network: thegn_core::config::Network::Nat,
                ..Default::default()
            }
        }

        let standard = thegn_core::config::SandboxConfig {
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..Default::default()
        };
        let local = spec(thegn_core::sandbox::Backend::Bwrap);
        assert!(should_auto_enable_nix_daemon_for_local_terminal(
            &standard, &local, true
        ));

        let non_nixos = spec(thegn_core::sandbox::Backend::Bwrap);
        assert!(!should_auto_enable_nix_daemon_for_local_terminal(
            &standard, &non_nixos, false
        ));

        let sealed = thegn_core::config::SandboxConfig {
            profile: thegn_core::config::SandboxProfile::Sealed,
            ..Default::default()
        };
        let sealed_spec = spec(thegn_core::sandbox::Backend::Bwrap);
        assert!(!should_auto_enable_nix_daemon_for_local_terminal(
            &sealed,
            &sealed_spec,
            true
        ));

        let explicitly_disabled = thegn_core::config::SandboxConfig {
            nix_daemon: Some(false),
            ..Default::default()
        };
        let disabled_spec = spec(thegn_core::sandbox::Backend::Bwrap);
        assert!(!should_auto_enable_nix_daemon_for_local_terminal(
            &explicitly_disabled,
            &disabled_spec,
            true,
        ));

        let explicitly_enabled = thegn_core::config::SandboxConfig {
            nix_daemon: Some(true),
            profile: thegn_core::config::SandboxProfile::Sealed,
            ..Default::default()
        };
        let enabled_spec = spec(thegn_core::sandbox::Backend::Bwrap);
        assert!(!should_auto_enable_nix_daemon_for_local_terminal(
            &explicitly_enabled,
            &enabled_spec,
            false,
        ));

        // Actual backend after fallback controls auto eligibility: never grant
        // the host daemon to an OCI backend or remote OCI engine.
        let mut remote_oci = spec(thegn_core::sandbox::Backend::Podman);
        remote_oci.oci_host = Some("ssh://builder".into());
        assert!(!should_auto_enable_nix_daemon_for_local_terminal(
            &standard,
            &remote_oci,
            true
        ));

        let mut no_network = spec(thegn_core::sandbox::Backend::Bwrap);
        no_network.network = thegn_core::config::Network::None;
        assert!(!should_auto_enable_nix_daemon_for_local_terminal(
            &standard,
            &no_network,
            true
        ));

        let mut network_policy = spec(thegn_core::sandbox::Backend::Bwrap);
        network_policy.network_block.push("*".into());
        assert!(!should_auto_enable_nix_daemon_for_local_terminal(
            &standard,
            &network_policy,
            true
        ));

        let mut network_allow = thegn_core::config::SandboxConfig::default();
        network_allow.network_allow.push("example.com".into());
        assert!(!should_auto_enable_nix_daemon_for_local_terminal(
            &network_allow,
            &local,
            true
        ));

        let mut requested_block = thegn_core::config::SandboxConfig::default();
        requested_block.network_block.push("example.com".into());
        assert!(!should_auto_enable_nix_daemon_for_local_terminal(
            &requested_block,
            &local,
            true
        ));

        let mut resolved_allow = spec(thegn_core::sandbox::Backend::Bwrap);
        resolved_allow.network_allow.push("example.com".into());
        assert!(!should_auto_enable_nix_daemon_for_local_terminal(
            &standard,
            &resolved_allow,
            true
        ));

        let network_audit = thegn_core::config::SandboxConfig {
            network_audit: true,
            ..Default::default()
        };
        assert!(!should_auto_enable_nix_daemon_for_local_terminal(
            &network_audit,
            &local,
            true
        ));
    }

    #[test]
    fn sealed_hint_terminal_refusals_name_standard() {
        let cfg = thegn_core::config::Config {
            sandbox: thegn_core::config::SandboxConfig {
                profile: thegn_core::config::SandboxProfile::Sealed,
                ..thegn_core::config::SandboxConfig::default()
            },
            ..thegn_core::config::Config::default()
        };
        let error = match sandbox_wrap_shell(&cfg, "unknown-backend", &["sh".into()]) {
            Err(error) => error,
            Ok(_) => panic!("unknown backend cannot create a sealed terminal shell"),
        };
        let message = format!("{error:#}");
        let global_route = message
            .find("set `profile = \"standard\"` in trusted config for compatibility")
            .expect("terminal refusal gives the global config route");
        assert!(
            message
                .find("thegn sandbox profile set standard")
                .is_none_or(|command| global_route < command),
            "the global config route comes before any per-worktree command: {message}"
        );
    }

    #[test]
    fn on_missing_fail_refuses_the_terminal_tab_instead_of_exiting() {
        // An empty chain never probes, so this does not depend on host runtimes.
        // The wrapper reads `$HOME` before resolving, so provide one.
        let _state = crate::testenv::IsolatedState::new();
        let cfg = thegn_core::config::Config {
            sandbox: thegn_core::config::SandboxConfig {
                backend_chain: vec![],
                on_missing: thegn_core::config::OnMissing::Fail,
                ..thegn_core::config::SandboxConfig::default()
            },
            ..thegn_core::config::Config::default()
        };
        // Before: `msg::die` exited the test process here.
        let Err(error) = sandbox_wrap_shell(&cfg, "auto", &["sh".into()]) else {
            panic!("on_missing = fail must refuse the tab");
        };
        assert!(
            format!("{error:#}").contains("on_missing = \"fail\""),
            "{error:#}"
        );
    }

    fn one_tab_session() -> Session {
        Session {
            id: "s1".into(),
            worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
            active: 0,
        }
    }

    #[test]
    fn editor_file_is_forgotten_with_its_pane() {
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let mut panes = Panes::new(tx);
        panes.insert_test_pane(7);
        panes.note_editor_file(7, "/repo/src/main.rs".into());
        panes.dispatch_panes.insert(7, 42);
        panes.spawn_times.insert(7, std::time::Instant::now());
        assert_eq!(panes.editor_file(7), Some("/repo/src/main.rs"));
        panes.table.remove(&7);
        panes.forget_pane_metadata(7);
        assert_eq!(panes.editor_file(7), None);
        assert!(!panes.dispatch_panes.contains_key(&7));
        assert!(panes.pane_age(7).is_none());
        panes.note_editor_file(8, "/repo/src/other.rs".into());
        assert!(panes.editor_files.is_empty());
    }

    #[test]
    fn forgetting_pane_before_first_output_clears_launch_timestamp() {
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let mut panes = Panes::new(tx);
        panes.insert_test_pane(7);
        panes.launch_started_at.insert(7, std::time::Instant::now());

        panes.table.remove(&7);
        panes.forget_pane_metadata(7);

        assert!(
            !panes.launch_started_at.contains_key(&7),
            "reaping a pane before its first output must clear its timing entry"
        );
    }

    #[test]
    fn closing_a_tab_retires_and_rekeys_pending_trackers_by_full_key() {
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let mut panes = Panes::new(tx);
        let now = std::time::Instant::now();
        panes.spawn_pending.insert(
            ("group".into(), 0, 7),
            crate::spawn_progress::SpawnProgress::kicked(now),
        );
        panes.spawn_pending.insert(
            ("group".into(), 1, 7),
            crate::spawn_progress::SpawnProgress::kicked(now),
        );
        panes.spawn_pending.insert(
            ("other".into(), 0, 7),
            crate::spawn_progress::SpawnProgress::kicked(now),
        );

        panes.on_tab_closed("group", 0);

        assert!(!panes.spawn_pending.contains_key(&("group".into(), 1, 7)));
        assert!(panes.spawn_pending.contains_key(&("group".into(), 0, 7)));
        assert!(panes.spawn_pending.contains_key(&("other".into(), 0, 7)));
        assert_eq!(panes.spawn_pending.len(), 2);
    }

    #[test]
    fn prewarm_requests_key_by_group_name_so_same_path_groups_stay_distinct() {
        // Two groups can share a worktree path (the resurrect adoption loop can
        // adopt two registry rows for one dir under different tab names). The
        // spec roundtrip must key by the unique group NAME, not the path, or a
        // result would route to the wrong group and the active tab + a same-path
        // neighbor would collide on one key. Assert prewarm carries the name.
        let mut session = Session {
            id: "s1".into(),
            worktrees: vec![
                WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
                WorktreeGroup::new("app/dup", GroupKind::Branch, "/tmp/app"),
            ],
            active: 0,
        };
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let panes = Panes::new(tx); // empty table → every leaf is "missing"

        let reqs = prewarm_requests(&panes, &mut session);
        let neighbor = reqs
            .iter()
            .find(|(name, _, _, _, _, _)| name == "app/dup")
            .expect("the same-path neighbor is pre-warmed under its own name");
        assert_eq!(neighbor.1, "/tmp/app", "the path is carried for the cwd");
        // The routing key (name, ti) is distinct from the active group's,
        // despite the shared path.
        assert_ne!(neighbor.0, "app/home");
    }

    #[test]
    fn tab_has_live_pane_distinguishes_a_split_from_a_full_bringup() {
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let mut panes = Panes::new(tx);

        // A single-leaf tab with nothing materialized yet: a full (re)bring-up,
        // so the fullscreen launch splash is appropriate.
        let mut tab = crate::session::Tab::new("t");
        tab.center = crate::center::CenterTree::Leaf(1);
        assert!(
            !panes.tab_has_live_pane(&tab),
            "no live pane yet → not a split"
        );

        // Split leaf 1 into a two-leaf tree, then bring leaf 1 live. Now the tab
        // already has content to show, so materializing leaf 2 is a quiet split.
        tab.center.split(1, crate::center::Dir::Row, 2);
        panes.insert_test_pane(1);
        assert!(
            panes.tab_has_live_pane(&tab),
            "existing live leaf → a split, keep the splash off"
        );
    }

    #[test]
    fn size_drifted_flags_a_pane_whose_emulator_outgrew_its_rect() {
        use std::sync::atomic::Ordering;
        // Deterministic inset: no pane padding, so `layout_framed` subtracts only
        // the 1-cell border ring (2 rows, 2 cols) from the center rect.
        crate::center::PANE_HPAD.store(0, Ordering::Relaxed);

        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let mut panes = Panes::new(tx);
        panes.insert_test_pane(1); // emulator starts 24x80
        let tree = crate::center::CenterTree::Leaf(1);

        // Center whose framed content rect is exactly the emulator size → the
        // compositor paints the whole grid, so no drift.
        let matched = Rect {
            x: 0,
            y: 0,
            cols: 82,
            rows: 26,
        };
        assert!(!size_drifted(&panes, &tree, matched));

        // The bug: a geometry change shrank the center (e.g. the drawer opened)
        // without a relayout. The emulator is still 24 rows but its rect is now
        // 20 — the compositor would clip the bottom 4 rows (the live tail) off,
        // unreachable. This must be flagged so the loop forces a relayout.
        let shrunk = Rect {
            x: 0,
            y: 0,
            cols: 82,
            rows: 22,
        };
        assert!(
            size_drifted(&panes, &tree, shrunk),
            "an emulator taller than its rect is the hidden-tail bug"
        );

        // A collapsed/hidden pane (behind a full-screen panel / zoomed zone,
        // content ≤ 1) is intentionally left at its real size by relayout, so it
        // must not count as drift — else it would pin need_relayout every frame.
        let hidden = Rect {
            x: 0,
            y: 0,
            cols: 82,
            rows: 3,
        }; // content rows == 1
        assert!(!size_drifted(&panes, &tree, hidden));

        // Once relayout snaps the pane to the shrunk rect, the drift clears.
        relayout(&mut panes, &tree, shrunk);
        assert!(!size_drifted(&panes, &tree, shrunk));
    }

    #[test]
    fn terminal_launch_spec_builds_ssh_mosh_and_local_argv() {
        let cfg = thegn_core::config::Config::default();

        let ssh = terminal_launch_spec(&cfg, "ssh user@host", "").expect("valid volume names");
        assert_eq!(ssh.argv, vec!["ssh".to_string(), "user@host".to_string()]);
        assert_eq!(ssh.backend, "host");
        assert!(ssh.cwd.is_none());

        // A bare target (no "ssh " prefix) is still treated as an ssh target.
        let bare = terminal_launch_spec(&cfg, "user@host", "").expect("valid volume names");
        assert_eq!(bare.argv, vec!["ssh".to_string(), "user@host".to_string()]);

        let mosh = terminal_launch_spec(&cfg, "mosh user@host", "").expect("valid volume names");
        assert_eq!(mosh.argv, vec!["mosh".to_string(), "user@host".to_string()]);

        // A target carrying flags (registered host on a non-default port) splits
        // into distinct argv entries, not one mangled hostname.
        let ported =
            terminal_launch_spec(&cfg, "ssh -p 2222 user@host", "").expect("valid volume names");
        assert_eq!(
            ported.argv,
            vec![
                "ssh".to_string(),
                "-p".to_string(),
                "2222".to_string(),
                "user@host".to_string()
            ]
        );

        // Empty connection → a local interactive shell (argv[0] is env-dependent).
        let local = terminal_launch_spec(&cfg, "", "").expect("valid volume names");
        assert!(!local.argv.is_empty());
        assert_eq!(local.backend, "host");

        // `host`/`none` are no-op backends: still a plain host shell.
        let host = terminal_launch_spec(&cfg, "", "host").expect("valid volume names");
        assert_eq!(host.backend, "host");

        // A remote terminal is never wrapped locally even with a backend set.
        let remote_wrapped =
            terminal_launch_spec(&cfg, "ssh user@host", "bwrap").expect("valid volume names");
        assert_eq!(remote_wrapped.argv[0], "ssh");
        assert_eq!(remote_wrapped.backend, "host");
    }

    #[test]
    fn terminal_launch_spec_wraps_local_shell_in_bwrap() {
        // A local shell + bwrap backend wraps the shell in a sandbox runtime and
        // exec's the raw shell inside. WHICH runtime is host-dependent:
        // `resolve_placed` selects bwrap only when it's actually available, and
        // otherwise falls THROUGH the sandbox chain to whatever is installed
        // (podman/docker on a CI runner with no bwrap) or a plain host shell.
        // So assert against the ACTUAL resolved argv — never the requested-
        // backend label (`terminal_launch_spec` records the requested name even
        // when the chain fell through) — so this test can't fail based on which
        // sandbox backends happen to be installed on the host.
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.enabled = true;
        // This asserts the bwrap wrapping, not the sealed refusal or the missing-backend halt.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.on_missing = thegn_core::config::OnMissing::Warn;
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
        let spec = terminal_launch_spec(&cfg, "", "bwrap").expect("valid volume names");
        assert!(!spec.argv.is_empty());
        // When bwrap is the runtime that actually resolved, it must front the
        // wrapping argv (the shell is exec'd inside) — modulo the optional
        // cpu-cap prefix `sandbox_cpucap` prepends, whose SHAPE is also
        // host-dependent: a `systemd-run --user --scope` transient unit when
        // the host has cgroup `cpu` delegation (with `env` around it so only
        // `systemd-run` sees the user bus), else the `ionice -c3 nice -n N`
        // priority fallback. If bwrap didn't resolve, the chain fell through —
        // nothing bwrap-specific to prove.
        if let Some(pos) = spec.argv.iter().position(|a| a.contains("bwrap")) {
            let prefix_ok = spec.argv[..pos].iter().all(|a| {
                matches!(
                    a.as_str(),
                    "ionice"
                        | "-c3"
                        | "nice"
                        | "-n"
                        | "systemd-run"
                        | "--user"
                        | "--scope"
                        | "--quiet"
                        | "--collect"
                        | "--expand-environment=no"
                        | "-p"
                        | "--"
                        | "env"
                        | "-u"
                        | "XDG_RUNTIME_DIR"
                        | "DBUS_SESSION_BUS_ADDRESS"
                ) || a.parse::<i64>().is_ok()
                    || a.starts_with("XDG_RUNTIME_DIR=")
                    || a.starts_with("DBUS_SESSION_BUS_ADDRESS=")
                    || a.starts_with("--slice=")
                    || a.starts_with("CPUQuota=")
            });
            assert!(
                prefix_ok,
                "only a cpu-priority prefix may precede bwrap: {:?}",
                spec.argv
            );
        }
    }

    #[test]
    fn terminal_invalid_configured_volume_refuses_before_no_spec_fallback() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox
            .volumes
            .insert("/tmp/state".into(), "/mnt/state".into());
        let error = sandbox_wrap_shell(&cfg, "bwrap", &["/bin/sh".into()])
            .expect_err("invalid configured volume must refuse before resolution");
        let error = error
            .downcast_ref::<thegn_core::sandbox::VolumeAdmissionError>()
            .expect("volume admission error");
        assert_eq!(error.name_len, "/tmp/state".len());
        assert!(!error.to_string().contains("/tmp/state"));
    }

    #[test]
    fn materialize_spawns_nothing_for_a_departed_leaf() {
        // The user closed the pane/tab while its spec batch was in flight: the
        // spec's `old` id is no longer a leaf of `tab.center`. The guard must
        // short-circuit BEFORE any PTY fork — nothing enters `panes.table` and
        // the tree is left un-remapped (no orphaned pane). The batch contains
        // ONLY the departed id so a real spawn would be detectable.
        let mut session = one_tab_session();
        let path = session.worktrees[0].path.clone();
        let tab = &mut session.worktrees[0].tabs[0];
        let leaf = tab.center.pane_ids()[0];
        let departed = leaf + 1000;
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        let cfg = thegn_core::config::Config::default();
        let spec = crate::agent::LaunchSpec {
            argv: vec!["/bin/sh".into()],
            cwd: None,
            env: Vec::new(),
            secret_env_file: None,
            backend: "host".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: false,
            provider_sandbox: false,
        };
        let chrome = layout::compute(160, 40, true, true);

        panes
            .materialize_with_specs(
                &cfg,
                tab,
                &path,
                &[(departed, spec)],
                chrome.center,
                &[],
                crate::provider_route::ProviderPaneRoutes::default(),
            )
            .unwrap();

        assert!(
            panes.table.is_empty(),
            "no pane may be spawned for a departed leaf"
        );
        assert_eq!(
            tab.center.pane_ids(),
            vec![leaf],
            "the tree stays un-remapped"
        );
        assert_eq!(tab.focused_pane, leaf, "focus stays on the surviving leaf");
    }

    fn host_spec(argv: &[&str], env: Vec<(String, String)>) -> crate::agent::LaunchSpec {
        crate::agent::LaunchSpec {
            argv: argv.iter().map(|a| (*a).to_string()).collect(),
            cwd: None,
            env,
            secret_env_file: None,
            backend: "host".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: false,
            provider_sandbox: false,
        }
    }

    /// A provider env named `cloud`: enough for the provider branch's config
    /// gate, which is all the loop used to need before it opened the database.
    fn provider_cfg() -> thegn_core::config::Config {
        let env = thegn_core::config::EnvConfig {
            placement: thegn_core::config::PlacementMode::Provider,
            ..Default::default()
        };
        thegn_core::config::Config {
            env: [("cloud".to_string(), env)].into_iter().collect(),
            ..Default::default()
        }
    }

    #[test]
    fn materialize_with_a_provider_env_opens_no_database_on_the_loop() {
        // THE-3105: with a provider env configured, the loop-side materialize
        // used to resolve the ssh/native route itself, opening the state
        // database for every leaf. Another connection holds the write lock
        // here for the whole spawn; the batch must complete without a single
        // open, on the route the worker handed it.
        let _state = crate::testenv::IsolatedState::new();
        let locker =
            thegn_core::db::Db::open_at(&_state.state_home().join("thegn/thegn.db")).unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let path = worktree.path().to_string_lossy().into_owned();
        let mut session = one_tab_session();
        let tab = &mut session.worktrees[0].tabs[0];
        let first = tab.center.pane_ids()[0];
        let second = first + 1000;
        assert!(tab.center.split(first, crate::center::Dir::Row, second));
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        let cfg = provider_cfg();
        assert!(crate::agent::provider_envs_configured(&cfg));
        let specs = [
            (first, host_spec(&["/bin/sh"], Vec::new())),
            (second, host_spec(&["/bin/sh"], Vec::new())),
        ];
        let routes = crate::provider_route::ProviderPaneRoutes::default()
            .with(first, crate::provider_route::ProviderPaneRoute::Bridge)
            .with(
                second,
                crate::provider_route::ProviderPaneRoute::Ssh {
                    argv: vec!["/bin/sh".into()],
                    fallback: Box::new(crate::provider_route::ProviderPaneRoute::Bridge),
                },
            );
        let chrome = layout::compute(160, 40, true, true);

        locker
            .conn_for_test()
            .execute_batch("BEGIN EXCLUSIVE")
            .unwrap();
        let before = thegn_core::db_open_stats::total_opens();
        panes
            .materialize_with_specs(&cfg, tab, &path, &specs, chrome.center, &[], routes)
            .expect("both leaves spawn while the database is locked");
        assert_eq!(
            thegn_core::db_open_stats::total_opens() - before,
            0,
            "the loop must not open the state database to open a provider pane"
        );
        assert!(panes.table.contains_key(&first) && panes.table.contains_key(&second));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_native_route_only_attaches_a_session_from_its_own_sandbox() {
        // THE-3105: the worktree was rebound to another sandbox while the
        // split's specs resolved. The carried decision names the NEW sandbox,
        // so a leaf whose persisted session belongs to the old one opens fresh
        // there; a leaf persisted in the new sandbox still reattaches.
        let _state = crate::testenv::IsolatedState::new();
        let worktree = tempfile::tempdir().unwrap();
        let path = worktree.path().to_string_lossy().into_owned();
        let mut session = one_tab_session();
        let tab = &mut session.worktrees[0].tabs[0];
        let stale = tab.center.pane_ids()[0];
        let current = stale + 1000;
        assert!(tab.center.split(stale, crate::center::Dir::Row, current));
        let persisted = |sandbox: &str, session: &str| crate::session::ProviderSession {
            provider: "sprites".into(),
            id: sandbox.into(),
            session: session.into(),
        };
        tab.pane_sessions
            .insert(stale, persisted("sb-old", "sess-old"));
        tab.pane_sessions
            .insert(current, persisted("sb-new", "sess-new"));
        let native = || crate::provider_route::ProviderPaneRoute::Native {
            shell: Box::new(crate::agent::NativeShell {
                provider: thegn_svc::provider::Provider::Sprites(
                    thegn_svc::provider::SpritesProvider::new("", "t", "sb-new"),
                ),
                provider_name: "sprites".into(),
                sandbox_id: "sb-new".into(),
                inner: "exec sh -l".into(),
                workdir: String::new(),
                env: Vec::new(),
            }),
            program: "sh".into(),
        };
        let routes = crate::provider_route::ProviderPaneRoutes::default()
            .with(stale, native())
            .with(current, native());
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        let cfg = provider_cfg();
        let specs = [
            (stale, host_spec(&["/bin/sh"], Vec::new())),
            (current, host_spec(&["/bin/sh"], Vec::new())),
        ];
        let chrome = layout::compute(160, 40, true, true);

        let before = thegn_core::db_open_stats::total_opens();
        panes
            .materialize_with_specs(&cfg, tab, &path, &specs, chrome.center, &[], routes)
            .expect("both leaves open as native stream panes");
        assert_eq!(thegn_core::db_open_stats::total_opens() - before, 0);

        // An attach seeds the pane's session at spawn; a fresh open has none
        // until the provider announces one.
        assert_eq!(
            panes.table[&current].provider_session(),
            Some(persisted("sb-new", "sess-new")),
            "a session persisted in the routed sandbox reattaches"
        );
        assert_eq!(
            panes.table[&stale].provider_session(),
            None,
            "a session from the previous sandbox must not be attached"
        );
        assert!(panes.table[&stale].is_stream());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_cooling_native_route_opens_a_leaf_without_a_saved_session_by_spec() {
        let _state = crate::testenv::IsolatedState::new();
        let worktree = tempfile::tempdir().unwrap();
        let path = worktree.path().to_string_lossy().into_owned();
        let mut session = one_tab_session();
        let tab = &mut session.worktrees[0].tabs[0];
        let leaf = tab.center.pane_ids()[0];
        let routes = crate::provider_route::ProviderPaneRoutes::default().with(
            leaf,
            crate::provider_route::ProviderPaneRoute::NativeSavedOnly {
                shell: Box::new(crate::agent::NativeShell {
                    provider: thegn_svc::provider::Provider::Sprites(
                        thegn_svc::provider::SpritesProvider::new("", "t", "sb-1"),
                    ),
                    provider_name: "sprites".into(),
                    sandbox_id: "sb-1".into(),
                    inner: "exec sh -l".into(),
                    workdir: String::new(),
                    env: Vec::new(),
                }),
                program: "sh".into(),
            },
        );
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        let specs = [(leaf, host_spec(&["/bin/sh"], Vec::new()))];
        let chrome = layout::compute(160, 40, true, true);
        panes
            .materialize_with_specs(
                &provider_cfg(),
                tab,
                &path,
                &specs,
                chrome.center,
                &[],
                routes,
            )
            .expect("the leaf opens through its launch spec");
        assert!(!panes.table[&leaf].is_stream());
    }

    #[test]
    fn materialize_mid_batch_spawn_failure_errs_and_leaves_tree_and_focus_untouched() {
        // Leaf 0 has a valid spec, leaf 1 names a program that cannot exec. The
        // failure must roll back the first live PTY and leave the tree and focus
        // on their reserved ids. Isolated so nothing touches the real state
        // root.
        let _state = crate::testenv::IsolatedState::new();
        let mut session = one_tab_session();
        let path = session.worktrees[0].path.clone();
        let tab = &mut session.worktrees[0].tabs[0];
        let first = tab.center.pane_ids()[0];
        // Keep the second id far from the allocator's initial high-water mark
        // to exercise materialization of a reserved leaf id.
        let second = first + 1000;
        assert!(tab.center.split(first, crate::center::Dir::Row, second));
        tab.focused_pane = first;
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        let cfg = thegn_core::config::Config::default();
        let specs = [
            (first, host_spec(&["/bin/sh"], Vec::new())),
            (
                second,
                host_spec(
                    &["/nonexistent/thegn-missing-program"],
                    vec![("GH_TOKEN".into(), "ghp_secret".into())],
                ),
            ),
        ];
        let chrome = layout::compute(160, 40, true, true);

        let err = panes
            .materialize_with_specs(
                &cfg,
                tab,
                &path,
                &specs,
                chrome.center,
                &[],
                crate::provider_route::ProviderPaneRoutes::default(),
            )
            .expect_err("a spawn failure mid-batch must surface as Err");

        let line = spawn_failure_line(&err);
        assert!(!line.is_empty());
        assert!(
            !line.contains("ghp_secret"),
            "the redacted failure line must not carry env secrets: {line}"
        );
        assert_eq!(
            tab.center.pane_ids(),
            vec![first, second],
            "the tree keeps its reserved ids after a partial batch"
        );
        assert_eq!(tab.focused_pane, first, "focus is not remapped");
        // THE-2004: the first leaf's freshly spawned pane is rolled back, not
        // left in `panes.table` as an orphaned live shell no leaf references.
        assert_eq!(
            panes.table.len(),
            0,
            "the first leaf's pane is rolled back after a partial batch"
        );
        // Its spawn bookkeeping goes with it: a stale spawn time would make
        // the crash debounce age a pane that no longer exists.
        assert!(
            panes.pane_age(first).is_none(),
            "a rolled-back pane keeps no spawn time"
        );
        assert!(panes.launch_started_at.is_empty());
        // Dropping it starts the detached terminate-and-reap; every in-flight
        // reaper settling proves the first leaf's child was reaped, not leaked.
        assert!(
            crate::pane_pty::drain_detached_reapers(std::time::Duration::from_secs(5)),
            "the rolled-back pane's child must be terminated and reaped"
        );
    }

    #[test]
    fn native_reattach_only_uses_a_session_from_the_same_provider_and_sandbox() {
        let session = |provider: &str, id: &str| crate::session::ProviderSession {
            provider: provider.into(),
            id: id.into(),
            session: "sess-1".into(),
        };
        assert_eq!(
            native_reattach_session(Some(&session("sprites", "sb-1")), "sprites", "sb-1"),
            Some("sess-1".to_string())
        );
        assert_eq!(
            native_reattach_session(Some(&session("Sprites", "sb-1")), "sprites", "sb-1"),
            Some("sess-1".to_string()),
            "provider identity matches the factory's case-insensitive normalization"
        );
        assert_eq!(
            native_reattach_session(Some(&session("daemon", "sb-1")), "sprites", "sb-1"),
            None,
            "a pane-daemon session is not a provider exec session"
        );
        assert_eq!(
            native_reattach_session(Some(&session("sprites", "sb-old")), "sprites", "sb-1"),
            None,
            "a session from a replaced sandbox cannot be reattached"
        );
        assert_eq!(native_reattach_session(None, "sprites", "sb-1"), None);
    }

    #[test]
    fn closing_a_pane_before_first_output_forgets_its_launch_stamp() {
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let mut panes = Panes::new(tx);
        panes.insert_test_pane(7);
        panes.launch_started_at.insert(7, std::time::Instant::now());
        panes.table.remove(&7);
        panes.forget_pane_metadata(7);
        assert!(
            panes.launch_started_at.is_empty(),
            "an explicit close must not leak the readiness stamp"
        );
    }

    #[test]
    fn detaching_a_pane_forgets_its_spawn_metadata() {
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let mut panes = Panes::new(tx);
        panes.insert_test_pane(7);
        panes.spawn_times.insert(7, std::time::Instant::now());
        panes.launch_started_at.insert(7, std::time::Instant::now());

        panes.detach_pane(7);

        assert!(!panes.table.contains_key(&7));
        assert!(panes.pane_age(7).is_none());
        assert!(!panes.launch_started_at.contains_key(&7));
    }

    #[test]
    fn partial_materialize_keeps_focus_and_history_on_live_leaves() {
        // The middle leaf is missing; the first and last leaves are already
        // live. Materialization must preserve the previously focused live leaf
        // in history so closing the current focus returns to it.
        let _state = crate::testenv::IsolatedState::new();
        let mut session = one_tab_session();
        let path = session.worktrees[0].path.clone();
        let tab = &mut session.worktrees[0].tabs[0];
        let first = tab.center.pane_ids()[0];
        let second = first + 1000;
        let third = first + 2000;
        assert!(tab.center.split(first, crate::center::Dir::Row, second));
        assert!(tab.center.split(second, crate::center::Dir::Row, third));
        tab.focus_history.clear();
        tab.focus_pane(third);
        tab.focus_pane(first);
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        panes.insert_test_pane(first);
        panes.insert_test_pane(third);
        let cfg = thegn_core::config::Config::default();
        let specs = [(second, host_spec(&["/bin/sh"], Vec::new()))];
        let chrome = layout::compute(160, 40, true, true);

        panes
            .materialize_with_specs(
                &cfg,
                tab,
                &path,
                &specs,
                chrome.center,
                &[],
                crate::provider_route::ProviderPaneRoutes::default(),
            )
            .expect("materialize the missing leaf");

        assert!(panes.table.contains_key(&second));
        assert_eq!(tab.focused_pane, first, "focus stays on the live leaf");

        assert!(
            tab.remove_pane_and_refocus(first),
            "close focused first leaf"
        );
        assert_eq!(tab.focused_pane, third, "focus returns to prior live leaf");
        assert_ne!(
            tab.focused_pane, first,
            "return target is not first tree leaf"
        );
    }

    #[test]
    fn materialize_with_missing_worktree_falls_back_to_home_and_succeeds() {
        // The isolated root is HOME: the fallback cwd lands inside it.
        let state = crate::testenv::IsolatedState::new();
        let mut session = one_tab_session();
        let missing = state.root().join("no-such-worktree");
        let path = missing.to_str().unwrap().to_string();
        let tab = &mut session.worktrees[0].tabs[0];
        let leaf = tab.center.pane_ids()[0];
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        let cfg = thegn_core::config::Config::default();
        let specs = [(leaf, host_spec(&["/bin/sh"], Vec::new()))];
        let chrome = layout::compute(160, 40, true, true);

        panes
            .materialize_with_specs(
                &cfg,
                tab,
                &path,
                &specs,
                chrome.center,
                &[],
                crate::provider_route::ProviderPaneRoutes::default(),
            )
            .expect("a missing worktree directory falls back to home, not Err");

        assert_eq!(panes.table.len(), 1);
        let ids = tab.center.pane_ids();
        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0], leaf, "materialization keeps the reserved leaf id");
        assert!(panes.table.contains_key(&leaf), "leaf maps to a live pane");
    }

    #[test]
    fn materialize_account_refusal_shell_failure_mid_batch_rolls_back_and_errs() {
        // THE-3479: leaf 0 opens a real shell; leaf 1's provider account read
        // is refused and the plain shell that replaces it cannot exec. The
        // batch must fail like the final PTY branch does (THE-2004): Err, the
        // first leaf's pane rolled back, tree and focus untouched. Before the
        // fix the failure was logged and skipped, so the batch returned Ok
        // with leaf 1 still unbacked and leaf 0's pane live.
        let _state = crate::testenv::IsolatedState::new();
        let mut session = one_tab_session();
        let path = session.worktrees[0].path.clone();
        let tab = &mut session.worktrees[0].tabs[0];
        let first = tab.center.pane_ids()[0];
        let second = first + 1000;
        assert!(tab.center.split(first, crate::center::Dir::Row, second));
        tab.focused_pane = first;
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        let refusal_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let refusal_ran_in_hook = std::sync::Arc::clone(&refusal_ran);
        panes.set_test_account_refusal(move |leaf| {
            if leaf == second {
                refusal_ran_in_hook.store(true, std::sync::atomic::Ordering::SeqCst);
                Some((
                    "account store unreadable".to_string(),
                    vec!["/nonexistent/thegn-missing-shell".to_string()],
                ))
            } else {
                None
            }
        });
        let cfg = thegn_core::config::Config::default();
        let specs = [
            (first, host_spec(&["/bin/sh"], Vec::new())),
            (second, host_spec(&["/bin/sh"], Vec::new())),
        ];
        let chrome = layout::compute(160, 40, true, true);

        let err = panes
            .materialize_with_specs(
                &cfg,
                tab,
                &path,
                &specs,
                chrome.center,
                &[],
                crate::provider_route::ProviderPaneRoutes::default(),
            )
            .expect_err("a plain-shell spawn failure mid-batch must surface as Err");

        assert!(
            refusal_ran.load(std::sync::atomic::Ordering::SeqCst),
            "materialization must reach the second leaf's refusal hook"
        );
        assert_eq!(
            err.to_string(),
            "spawn child",
            "the forced shell exec failed"
        );

        assert_eq!(tab.center.pane_ids(), vec![first, second]);
        assert_eq!(tab.focused_pane, first, "focus is not remapped");
        assert!(
            panes.table.is_empty(),
            "the first leaf's pane is rolled back after a partial batch"
        );
        assert!(
            crate::pane_pty::drain_detached_reapers(std::time::Duration::from_secs(5)),
            "the rolled-back pane's child must be terminated and reaped"
        );
    }

    /// A one-leaf tab whose leaf has a persisted daemon session, with a
    /// daemon route whose attach effect is a test stand-in.
    fn daemon_reattach_fixture() -> (Session, Panes, u32) {
        let mut session = one_tab_session();
        let tab = &mut session.worktrees[0].tabs[0];
        let leaf = tab.center.pane_ids()[0];
        tab.pane_sessions.insert(
            leaf,
            crate::session::ProviderSession {
                provider: "daemon".into(),
                id: "local".into(),
                session: "warm-1".into(),
            },
        );
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        let mut daemon_cfg = thegn_core::config::Config::default().daemon;
        daemon_cfg.enabled = true;
        panes.set_daemon_config(daemon_cfg);
        panes.set_test_daemon_spawn(|panes, session| {
            let session = session.ok_or_else(|| anyhow::anyhow!("attach target missing"))?;
            Ok(panes.insert_test_daemon_pane(session.to_string()))
        });
        (session, panes, leaf)
    }

    #[test]
    fn daemon_reattach_is_refused_while_the_worktree_is_being_removed() {
        // THE-3479 / THE-728: the warm-reattach's fallback spec can open a
        // fresh shell, so it must take cleanup admission like every other
        // pane open. Before the fix the daemon branch skipped admission and
        // reattached into a worktree whose destroy held the lock.
        let _state = crate::testenv::IsolatedState::new();
        let worktree = tempfile::tempdir().unwrap();
        let path = worktree.path().to_str().unwrap().to_string();
        let (mut session, mut panes, leaf) = daemon_reattach_fixture();
        let _destroy =
            crate::worktree_admission::DestroyLock::try_acquire(&[worktree.path()]).unwrap();
        let cfg = thegn_core::config::Config::default();
        let specs = [(leaf, host_spec(&["/bin/sh"], Vec::new()))];
        let chrome = layout::compute(160, 40, true, true);

        let err = panes
            .materialize_with_specs(
                &cfg,
                &mut session.worktrees[0].tabs[0],
                &path,
                &specs,
                chrome.center,
                &[],
                crate::provider_route::ProviderPaneRoutes::default(),
            )
            .expect_err("no pane may open in a worktree being removed");

        assert_eq!(err.to_string(), crate::worktree_admission::REMOVING_MESSAGE);
        assert!(
            panes.test_daemon_spawn_log.is_empty(),
            "the daemon attach must not be attempted"
        );
        assert!(panes.table.is_empty(), "no pane was opened");
    }

    #[test]
    fn daemon_reattach_checks_admission_for_an_already_absent_worktree() {
        // THE-3479 / THE-728: removal may unlink the directory before it
        // releases the destroy lock. Admission must still key on the known
        // worktree root when the fallback cwd has moved to HOME.
        let _state = crate::testenv::IsolatedState::new();
        let worktree = tempfile::tempdir().unwrap();
        let path = worktree.path().to_path_buf();
        let _destroy = crate::worktree_admission::DestroyLock::try_acquire(&[&path]).unwrap();
        std::fs::remove_dir_all(&path).unwrap();
        let (mut session, mut panes, leaf) = daemon_reattach_fixture();
        let cfg = thegn_core::config::Config::default();
        let specs = [(leaf, host_spec(&["/bin/sh"], Vec::new()))];
        let chrome = layout::compute(160, 40, true, true);

        let err = panes
            .materialize_with_specs(
                &cfg,
                &mut session.worktrees[0].tabs[0],
                path.to_str().unwrap(),
                &specs,
                chrome.center,
                &[],
                crate::provider_route::ProviderPaneRoutes::default(),
            )
            .expect_err("a stale tab must not attach while removal still holds its lock");

        assert_eq!(err.to_string(), crate::worktree_admission::REMOVING_MESSAGE);
        assert!(panes.test_daemon_spawn_log.is_empty());
        assert!(panes.table.is_empty());
    }

    #[test]
    fn daemon_reattach_scrubs_git_wrapper_and_git_env_from_the_fallback_spec() {
        // THE-3479: the attach's fallback spec reaches the daemon with the
        // same Git scrub `spawn_argv_env_in` applies. Before the fix the
        // `env -u GIT_* --` wrapper and GIT_* variables rode through as-is.
        let _state = crate::testenv::IsolatedState::new();
        let worktree = tempfile::tempdir().unwrap();
        let path = worktree.path().to_str().unwrap().to_string();
        let (mut session, mut panes, leaf) = daemon_reattach_fixture();
        let cfg = thegn_core::config::Config::default();
        let specs = [(
            leaf,
            host_spec(
                &["env", "-u", "GIT_DIR", "--", "/bin/sh"],
                vec![
                    ("GIT_DIR".into(), "/wrong/repository".into()),
                    ("SAFE_VALUE".into(), "kept".into()),
                ],
            ),
        )];
        let chrome = layout::compute(160, 40, true, true);

        panes
            .materialize_with_specs(
                &cfg,
                &mut session.worktrees[0].tabs[0],
                &path,
                &specs,
                chrome.center,
                &[],
                crate::provider_route::ProviderPaneRoutes::default(),
            )
            .expect("the warm reattach succeeds");

        assert_eq!(
            panes.test_daemon_spawn_log,
            vec![(
                vec!["/bin/sh".to_string()],
                vec![("SAFE_VALUE".to_string(), "kept".to_string())],
            )]
        );
        assert_eq!(panes.table.len(), 1);
    }

    /// THE-4605: with a remote server selected, a command resolved here opens
    /// nowhere (not there, and not as an in-process fallback), while a leaf
    /// the server resolves passes no argv or env to the pane route.
    #[test]
    fn a_remote_selection_refuses_local_argv_and_opens_server_launches() {
        let _state = crate::testenv::IsolatedState::new();
        let (mut session, mut panes, leaf) = daemon_reattach_fixture();
        panes.set_control_addr(Some(thegn_svc::control::client::ControlAddr::Tcp {
            addr: "127.0.0.1:9".into(),
            token: "fixture".into(),
        }));
        let cfg = thegn_core::config::Config::default();
        let chrome = layout::compute(160, 40, true, true);

        let err = panes
            .spawn_argv(&["/bin/sh".to_string()], None, chrome.center)
            .expect_err("a local argv must not open with a server selected");
        assert!(err.to_string().contains("remote server"), "{err}");
        assert!(panes.table.is_empty());
        assert!(panes.test_daemon_spawn_log.is_empty());

        let specs = [(
            leaf,
            crate::agent::LaunchSpec::for_server("shell", "/srv/app/wt"),
        )];
        panes
            .materialize_with_specs(
                &cfg,
                &mut session.worktrees[0].tabs[0],
                "/srv/app/wt",
                &specs,
                chrome.center,
                &[],
                crate::provider_route::ProviderPaneRoutes::default(),
            )
            .expect("the server launch opens");
        assert_eq!(
            panes.test_daemon_spawn_log,
            vec![(Vec::<String>::new(), Vec::<(String, String)>::new())]
        );
        assert_eq!(panes.table.len(), 1);
    }

    #[test]
    fn prewarm_targets_returns_clamped_neighbors_excluding_active() {
        // Middle of a list: both neighbors.
        assert_eq!(prewarm_targets(2, 5, 1), vec![1, 3]);
        // First tab: only the right neighbor.
        assert_eq!(prewarm_targets(0, 5, 1), vec![1]);
        // Last tab: only the left neighbor.
        assert_eq!(prewarm_targets(4, 5, 1), vec![3]);
        // Single tab: nothing to pre-warm.
        assert_eq!(prewarm_targets(0, 1, 1), Vec::<usize>::new());
        // Empty / zero-radius: nothing.
        assert_eq!(prewarm_targets(0, 0, 1), Vec::<usize>::new());
        assert_eq!(prewarm_targets(2, 5, 0), Vec::<usize>::new());
        // Wider radius clamps at the ends.
        assert_eq!(prewarm_targets(1, 5, 2), vec![0, 2, 3]);
    }

    #[test]
    fn relayout_skips_panes_hidden_behind_a_fullscreen_panel() {
        // Spawned panes read SHELL; pin it to one that exists, restored on
        // drop. Materialize reaches the state DB, so isolate it from the real
        // state root too (the THE-744 guard panics on a real-path test write).
        // One guard: `EnvVarGuard` and `IsolatedState` share `ENV_LOCK`.
        let _state = crate::testenv::IsolatedState::with_env(&[("SHELL", "/bin/sh")]);
        let mut session = one_tab_session();
        let chrome = layout::compute(160, 40, true, true);
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        let path = session.worktrees[0].path.clone();
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.enabled = false;
        let specs: Vec<(u32, crate::agent::LaunchSpec)> = panes
            .missing_leaves(&session.worktrees[0].tabs[0])
            .into_iter()
            .map(|id| {
                (
                    id,
                    crate::agent::launch_spec(&cfg, &path, None, "shell").unwrap(),
                )
            })
            .collect();
        panes
            .materialize_with_specs(
                &cfg,
                &mut session.worktrees[0].tabs[0],
                &path,
                &specs,
                chrome.center,
                &[],
                crate::provider_route::ProviderPaneRoutes::default(),
            )
            .unwrap();

        let tree = session.worktrees[0].tabs[0].center.clone();
        let id = match &tree {
            crate::center::CenterTree::Leaf(id) => *id,
            _ => panic!("expected a single leaf pane"),
        };

        // A real rect sizes the pane.
        relayout(
            &mut panes,
            &tree,
            Rect {
                x: 0,
                y: 0,
                cols: 120,
                rows: 30,
            },
        );
        let real = panes.table.get(&id).unwrap().size();
        assert!(
            real.0 > 1 && real.1 > 1,
            "pane sized to a real rect: {real:?}"
        );

        // A degenerate rect (center hidden behind a full-screen panel) must NOT
        // resize the pane — that 1-col reflow destroys the shell's content.
        relayout(
            &mut panes,
            &tree,
            Rect {
                x: 0,
                y: 0,
                cols: 1,
                rows: 30,
            },
        );
        assert_eq!(
            panes.table.get(&id).unwrap().size(),
            real,
            "a hidden (1-col) pane keeps its real size"
        );

        // Retracting back to a real rect resizes it again.
        relayout(
            &mut panes,
            &tree,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20,
            },
        );
        assert_ne!(
            panes.table.get(&id).unwrap().size(),
            real,
            "a real rect resizes the pane"
        );
    }

    #[test]
    fn toggle_drawer_spawns_and_closes_drawer_pane() {
        // The test spawns a drawer, which reads SHELL. Pin it to one that
        // exists, restored on drop. Materialize reaches the state DB, so
        // isolate it from the real state root too (the THE-744 guard panics
        // on a real-path test write). One guard: `EnvVarGuard` and
        // `IsolatedState` share `ENV_LOCK`.
        let _state = crate::testenv::IsolatedState::with_env(&[("SHELL", "/bin/sh")]);
        let mut session = one_tab_session();
        let chrome = layout::compute(160, 40, true, true);

        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        let path = session.worktrees[0].path.clone();
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.enabled = false;
        // Two-phase materialize: resolve a shell launch spec per missing leaf
        // (the loop does this off-thread), then spawn under the leaf's id.
        let specs: Vec<(u32, crate::agent::LaunchSpec)> = panes
            .missing_leaves(&session.worktrees[0].tabs[0])
            .into_iter()
            .map(|id| {
                (
                    id,
                    crate::agent::launch_spec(&cfg, &path, None, "shell").unwrap(),
                )
            })
            .collect();
        panes
            .materialize_with_specs(
                &cfg,
                &mut session.worktrees[0].tabs[0],
                &path,
                &specs,
                chrome.center,
                &[],
                crate::provider_route::ProviderPaneRoutes::default(),
            )
            .unwrap();

        let mut drawer: Option<u32> = None;
        let mut dirty = false;

        let simulate_toggle = |drawer: &mut Option<u32>, panes: &mut Panes, dirty: &mut bool| {
            if drawer.is_some() {
                if let Some(id) = drawer.take() {
                    panes.table.remove(&id);
                }
            } else {
                let p = panes
                    .spawn(&thegn_core::config::Config::default(), None, chrome.center)
                    .ok();
                if let Some(id) = p {
                    *drawer = Some(id);
                }
            }
            *dirty = true;
        };

        // Initially no drawer
        assert!(drawer.is_none());
        assert_eq!(panes.table.len(), 1); // just the materialized center pane

        // Toggle ON
        simulate_toggle(&mut drawer, &mut panes, &mut dirty);
        assert!(drawer.is_some());
        assert_eq!(panes.table.len(), 2);
        assert!(dirty);

        // Toggle OFF
        simulate_toggle(&mut drawer, &mut panes, &mut dirty);
        assert!(drawer.is_none());
        assert_eq!(panes.table.len(), 1);
    }

    #[test]
    fn shell_argv_defaults_to_interactive_non_login() {
        assert_eq!(
            shell_argv_from("/run/current-system/sw/bin/fish", false),
            vec![
                "/run/current-system/sw/bin/fish".to_string(),
                "-i".to_string()
            ]
        );
        assert_eq!(
            shell_argv_from("/bin/zsh", false),
            vec!["/bin/zsh".to_string(), "-i".to_string()]
        );
        assert_eq!(
            shell_argv_from("/opt/custom-shell", false),
            vec!["/opt/custom-shell".to_string()]
        );
    }

    #[test]
    fn external_sole_center_pane_exit_is_replaced_with_fresh_shell_pane() {
        let mut tab = crate::session::Tab::new("1");
        tab.center = crate::center::CenterTree::Leaf(7);
        tab.focused_pane = 7;

        assert!(replace_single_dead_center_pane(&mut tab, 7, 42));
        assert_eq!(tab.center.pane_ids(), vec![42]);
        assert_eq!(tab.focused_pane, 42);
    }

    #[test]
    fn prewarm_requests_clamp_a_stale_active_group_index() {
        // A background reap can leave `session.active` past the end; the
        // session resolves it to the last group, so prewarm must too instead
        // of panicking on the out-of-range index.
        let mut session = Session {
            id: "s1".into(),
            worktrees: vec![
                WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
                WorktreeGroup::new("app/b", GroupKind::Branch, "/tmp/app-b"),
            ],
            active: 9,
        };
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let panes = Panes::new(tx);

        let reqs = prewarm_requests(&panes, &mut session);

        let names: Vec<&str> = reqs.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(
            names,
            vec!["app/home"],
            "the clamped active group (the last) pre-warms its neighbor"
        );
    }

    #[test]
    fn prewarm_requests_clamp_a_stale_active_tab_index() {
        // A stale `active_tab` resolves to the last tab
        // (`WorktreeGroup::active_tab`), so its left neighbor is pre-warmed.
        let mut session = one_tab_session();
        let g = &mut session.worktrees[0];
        g.add_tab();
        g.add_tab();
        g.active_tab = 7;
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let panes = Panes::new(tx);

        let reqs = prewarm_requests(&panes, &mut session);

        let tabs: Vec<usize> = reqs.iter().map(|r| r.2).collect();
        assert_eq!(tabs, vec![1], "the neighbor of the clamped last tab");
    }

    #[test]
    #[cfg(not(windows))]
    fn fallback_shell_candidates_use_the_current_users_profile() {
        let candidates = fallback_shell_candidates(Some("build-user"));
        assert_eq!(candidates[0], "/etc/profiles/per-user/build-user/bin/zsh");
        assert!(
            candidates
                .iter()
                .filter(|c| c.starts_with("/etc/profiles/per-user/"))
                .all(|c| c == "/etc/profiles/per-user/build-user/bin/zsh"),
            "no other user's profile is probed: {candidates:?}"
        );
        assert_eq!(candidates.last().map(String::as_str), Some("/bin/sh"));

        for user in [None, Some(""), Some(".."), Some("a/b")] {
            let candidates = fallback_shell_candidates(user);
            assert!(
                !candidates
                    .iter()
                    .any(|c| c.starts_with("/etc/profiles/per-user/")),
                "{user:?} must not produce a per-user probe: {candidates:?}"
            );
        }
    }

    #[test]
    fn terminal_connection_words_keep_backslashes_inside_double_quotes() {
        assert_eq!(
            terminal_connection_words(r#"ssh -i "C:\keys\id" host"#),
            vec!["ssh", "-i", r"C:\keys\id", "host"]
        );
        // The POSIX double-quote escapes still apply.
        assert_eq!(
            terminal_connection_words(r#"ssh host "a\"b\\c\$d""#),
            vec!["ssh", "host", r#"a"b\c$d"#]
        );
        // Outside quotes a backslash still escapes any character.
        assert_eq!(
            terminal_connection_words(r"ssh my\ host"),
            vec!["ssh", "my host"]
        );
        // Single-quoted words stay fully literal.
        assert_eq!(terminal_connection_words(r"ssh 'a\b'"), vec!["ssh", r"a\b"]);
        // The persisted encoding still round-trips.
        let argv = vec!["ssh".to_string(), r#"a b'c"d\e"#.to_string()];
        assert_eq!(
            terminal_connection_words(&terminal_connection_string(&argv)),
            argv
        );
    }

    #[test]
    fn pane_shell_resolution_falls_back_when_shell_env_points_to_missing_binary() {
        let shell = resolve_pane_shell_uncached(Some("/definitely/missing/thegn-shell".into()));

        assert_ne!(shell, "/definitely/missing/thegn-shell");
        assert!(
            std::path::Path::new(&shell).is_file(),
            "fallback shell should exist on disk: {shell}"
        );
    }

    #[test]
    fn repeated_pane_shell_resolution_reuses_cached_probe() {
        let cache = std::sync::Mutex::new(PaneShellCache::default());
        let now = std::time::Instant::now();
        let key = (
            Some("/example/shell".to_string()),
            Some(std::ffi::OsString::from("/example/bin")),
            None,
        );
        let mut probes = 0;
        let first = prepare_pane_shell_argv_with(
            &cache,
            key.clone(),
            Some("/example/shell".to_string()),
            false,
            now,
            |_| true,
            |_| {
                probes += 1;
                "/example/bin/zsh".to_string()
            },
        );
        let second = prepare_pane_shell_argv_with(
            &cache,
            key.clone(),
            Some("/example/shell".to_string()),
            false,
            now,
            |_| true,
            |_| {
                probes += 1;
                "/example/bin/bash".to_string()
            },
        );

        assert_eq!(
            first,
            vec!["/example/bin/zsh".to_string(), "-i".to_string()]
        );
        assert_eq!(second, first);
        assert_eq!(probes, 1, "the second pane launch should skip shell probes");

        let removed_target = prepare_pane_shell_argv_with(
            &cache,
            key,
            Some("/example/shell".to_string()),
            false,
            now + PANE_SHELL_CACHE_TTL,
            |_| true,
            |_| {
                probes += 1;
                "/example/bin/bash".to_string()
            },
        );
        assert_eq!(
            removed_target,
            vec!["/example/bin/bash".to_string(), "-i".to_string()]
        );
        assert_eq!(probes, 2, "expired shell resolutions should be re-probed");
    }

    #[test]
    fn missing_cached_shell_is_refreshed_before_ttl_expires() {
        let cache = std::sync::Mutex::new(PaneShellCache::default());
        let now = std::time::Instant::now();
        let dir = tempfile::tempdir().unwrap();
        let cached_path = dir.path().join("shell");
        std::fs::write(&cached_path, "shell").unwrap();
        let cached_shell = cached_path.to_string_lossy().into_owned();
        let key = (Some(cached_shell.clone()), None, None);
        let mut probes = 0;
        let first = cached_pane_shell(
            &cache,
            key.clone(),
            now,
            |shell| std::path::Path::new(shell).is_file(),
            || {
                probes += 1;
                cached_shell.clone()
            },
        );
        std::fs::remove_file(&cached_path).unwrap();
        let refreshed = cached_pane_shell(
            &cache,
            key,
            now + std::time::Duration::from_secs(1),
            |shell| std::path::Path::new(shell).is_file(),
            || {
                probes += 1;
                "/example/bin/bash".into()
            },
        );
        assert_eq!(first, cached_shell);
        assert_eq!(refreshed, "/example/bin/bash");
        assert_eq!(
            probes, 2,
            "a vanished cached target is resolved again immediately"
        );
    }

    #[test]
    fn shell_argv_honors_login_override() {
        assert_eq!(
            shell_argv_from("/bin/bash", true),
            vec!["/bin/bash".to_string(), "-l".to_string()]
        );
    }

    #[test]
    fn shell_argv_windows_shells_take_no_posix_flags() {
        // pwsh/cmd have no login or `-i` mode: bare argv, login flag ignored.
        for login in [false, true] {
            assert_eq!(
                shell_argv_from(r"C:\Program Files\PowerShell\7\pwsh.exe", login),
                vec![r"C:\Program Files\PowerShell\7\pwsh.exe".to_string()]
            );
            assert_eq!(
                shell_argv_from("cmd.exe", login),
                vec!["cmd.exe".to_string()]
            );
        }
    }

    #[test]
    fn tool_drawer_argv_runs_configured_command_inside_shell() {
        let argv = tool_drawer_argv("${EDITOR:-vi} .");
        assert_eq!(argv[1], "-lc");
        // A parameter expansion as the command word is not provably a simple
        // external command, so it keeps the shell rather than `exec`.
        assert_eq!(argv[2], "${EDITOR:-vi} .");
        let argv = tool_drawer_argv("lazygit");
        assert_eq!(argv[2], "exec lazygit");
    }

    #[test]
    fn git_scrub_prefix_is_removed_only_for_exact_git_env_wrapper() {
        let wrapped = [
            "env",
            "-u",
            "GIT_DIR",
            "-u",
            "GIT_WORK_TREE",
            "--",
            "git",
            "status",
        ]
        .map(str::to_owned);
        assert_eq!(strip_git_scrub_prefix(&wrapped), Some(&wrapped[6..]));
        assert_eq!(
            git_scrubbed_env(&[
                ("GIT_DIR".into(), "/wrong/repository".into()),
                ("SAFE_VALUE".into(), "kept".into()),
            ]),
            vec![("SAFE_VALUE".into(), "kept".into())]
        );

        for malformed in [
            vec!["env", "-u", "FOO", "--", "git"],
            vec!["env", "-u", "GIT_DIR", "GIT_WORK_TREE=x", "--", "git"],
            vec!["env", "-u", "GIT_DIR", "git"],
            vec!["env", "-u", "GIT_DIR", "--"],
        ] {
            let malformed = malformed.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(
                strip_git_scrub_prefix(&malformed).is_none(),
                "malformed wrapper must remain untouched: {malformed:?}"
            );
        }
    }

    #[test]
    fn spawn_failure_line_redacts_sensitive_assignments() {
        let err = anyhow::anyhow!("spawn child").context("GH_TOKEN=ghp_secret exec failed");
        let line = spawn_failure_line(&err);
        assert!(!line.contains("ghp_secret"));
        assert!(line.contains("spawn child"));
    }

    #[test]
    fn spawn_failure_line_redacts_embedded_command_line_and_keeps_os_cause() {
        let err = anyhow::anyhow!(
            "CreateProcessW `\"C:\\tools\\watcher.exe\" --token positional-secret in cwd failed: injected` in cwd `C:\\work` failed: The system cannot find the file specified (os error 2)"
        );
        let line = spawn_failure_line(&err);
        assert!(line.contains("The system cannot find the file specified"));
        assert!(line.contains("os error 2"));
        assert!(line.contains("command line redacted"));
        assert!(!line.contains("positional-secret"));
        assert!(!line.contains("watcher.exe"));
    }

    #[test]
    fn daemon_fallback_notice_names_the_degradation_and_never_carries_secrets() {
        let err = anyhow::anyhow!("connect refused").context("GH_TOKEN=ghp_secret exec failed");
        let line = spawn_failure_line(&err);

        let spawn = daemon_fallback_notice(DaemonFallback::Spawn, &line, "");
        assert!(spawn.contains("in-process"));
        assert!(spawn.contains("connect refused"));
        assert!(!spawn.contains("ghp_secret"));

        let reattach = daemon_fallback_notice(DaemonFallback::Reattach, &line, "");
        assert!(reattach.contains("fresh pane"));
        assert!(!reattach.contains("ghp_secret"));

        let ssh_over_wss = daemon_fallback_notice(DaemonFallback::SshOverWss, &line, "");
        assert!(ssh_over_wss.contains("SSH-over-WebSocket"));
        assert!(ssh_over_wss.contains("connect refused"));
        assert!(!ssh_over_wss.contains("ghp_secret"));

        let native_exec = daemon_fallback_notice(DaemonFallback::NativeExec, &line, "");
        assert!(native_exec.contains("provider exec"));
        assert!(native_exec.contains("connect refused"));
        assert!(!native_exec.contains("ghp_secret"));
    }

    #[test]
    fn daemon_fallback_notice_points_every_kind_at_the_support_bundle() {
        let err = anyhow::anyhow!("connect refused").context("GH_TOKEN=ghp_secret exec failed");
        let line = spawn_failure_line(&err);
        let kinds = [
            DaemonFallback::Spawn,
            DaemonFallback::Reattach,
            DaemonFallback::SshOverWss,
            DaemonFallback::NativeExec,
        ];

        for kind in kinds {
            let notice = daemon_fallback_notice(kind, &line, "");
            assert!(notice.ends_with(FALLBACK_BUNDLE_HINT), "{notice}");
            assert!(notice.contains("thegn doctor bundle"), "{notice}");
            assert!(!notice.contains("ghp_secret"), "{notice}");
        }
    }

    #[test]
    fn daemon_fallback_notice_hint_is_a_single_trailing_sentence() {
        let line = spawn_failure_line(&anyhow::anyhow!("connect refused"));
        let kinds = [
            DaemonFallback::Spawn,
            DaemonFallback::Reattach,
            DaemonFallback::SshOverWss,
            DaemonFallback::NativeExec,
        ];

        for kind in kinds {
            let notice = daemon_fallback_notice(kind, &line, "");
            assert_eq!(notice.matches("thegn doctor bundle").count(), 1);
            assert!(notice.ends_with(FALLBACK_BUNDLE_HINT));
        }
    }

    #[test]
    fn crash_report_hint_none_one_many() {
        use std::path::PathBuf;
        assert_eq!(crash_report_hint(&[]), "");
        let one = [PathBuf::from("/state/crash/a.txt")];
        assert_eq!(
            crash_report_hint(&one),
            " Newest unacknowledged crash report: /state/crash/a.txt."
        );
        let many = [
            PathBuf::from("/state/crash/old.txt"),
            PathBuf::from("/state/crash/new.txt"),
        ];
        let hint = crash_report_hint(&many);
        assert!(hint.contains("new.txt"), "{hint}");
        assert!(!hint.contains("old.txt"), "{hint}");
    }

    #[test]
    fn crash_report_hint_replaces_control_characters() {
        let hint = crash_report_hint(&[std::path::PathBuf::from("/state/cr\u{1b}[31m\nash.txt")]);
        assert!(!hint.chars().any(|c| c.is_control()), "{hint:?}");
        assert!(hint.contains("ash.txt"));
    }

    #[test]
    fn daemon_fallback_notice_with_crash_hint_keeps_one_bundle_pointer() {
        let line = spawn_failure_line(&anyhow::anyhow!("connect refused"));
        let hint = crash_report_hint(&[std::path::PathBuf::from("/state/crash/x.txt")]);
        let kinds = [
            DaemonFallback::Spawn,
            DaemonFallback::Reattach,
            DaemonFallback::SshOverWss,
            DaemonFallback::NativeExec,
        ];
        for kind in kinds {
            let notice = daemon_fallback_notice(kind, &line, &hint);
            assert_eq!(notice.matches("thegn doctor bundle").count(), 1, "{notice}");
            assert!(notice.contains("/state/crash/x.txt"), "{notice}");
            assert!(notice.ends_with(FALLBACK_BUNDLE_HINT), "{notice}");
        }
    }

    #[test]
    fn ssh_over_wss_and_native_exec_notices_are_distinct() {
        let line = spawn_failure_line(&anyhow::anyhow!("boom"));
        let wss = daemon_fallback_notice(DaemonFallback::SshOverWss, &line, "");
        let native = daemon_fallback_notice(DaemonFallback::NativeExec, &line, "");
        assert!(wss.contains("SSH-over-WebSocket") && wss.contains("boom"));
        assert!(native.contains("provider exec") && native.contains("boom"));
        assert_ne!(wss, native);
    }

    #[test]
    fn daemon_fallback_notice_is_claimed_once_per_kind() {
        use std::sync::atomic::AtomicBool;

        let flags = [
            AtomicBool::new(false),
            AtomicBool::new(false),
            AtomicBool::new(false),
            AtomicBool::new(false),
        ];
        assert!(claim_daemon_fallback_notice(&flags, DaemonFallback::Spawn));
        assert!(!claim_daemon_fallback_notice(&flags, DaemonFallback::Spawn));
        assert!(claim_daemon_fallback_notice(
            &flags,
            DaemonFallback::Reattach
        ));
        assert!(!claim_daemon_fallback_notice(
            &flags,
            DaemonFallback::Reattach
        ));
        assert!(claim_daemon_fallback_notice(
            &flags,
            DaemonFallback::SshOverWss
        ));
        assert!(!claim_daemon_fallback_notice(
            &flags,
            DaemonFallback::SshOverWss
        ));
        assert!(claim_daemon_fallback_notice(
            &flags,
            DaemonFallback::NativeExec
        ));
        assert!(!claim_daemon_fallback_notice(
            &flags,
            DaemonFallback::NativeExec
        ));
    }

    #[test]
    fn daemon_fallback_notice_kinds_use_distinct_latch_slots() {
        let kinds = [
            DaemonFallback::Spawn,
            DaemonFallback::Reattach,
            DaemonFallback::SshOverWss,
            DaemonFallback::NativeExec,
        ];

        for (expected, kind) in kinds.into_iter().enumerate() {
            assert_eq!(kind.slot(), expected);
            assert!(kind.slot() < DAEMON_FALLBACK_KINDS);
        }
    }

    #[test]
    fn materialize_rollback_detaches_reattached_panes_and_kills_fresh_ones() {
        // leaf -> spawned pane id. Panes 11 and 13 reattached a surviving
        // session; 12 and 14 were freshly opened.
        let spawned: std::collections::HashMap<u32, u32> =
            [(1, 11), (2, 12), (3, 13), (4, 14)].into_iter().collect();
        let reattached: std::collections::HashSet<u32> = [11, 13].into_iter().collect();

        let (detach, kill) = super::materialize_rollback_plan(&spawned, &reattached);

        assert_eq!(detach, vec![11, 13], "reattached sessions must survive");
        assert_eq!(kill, vec![12, 14], "fresh panes are killed and reaped");

        let none = std::collections::HashSet::new();
        let (detach, kill) = super::materialize_rollback_plan(&spawned, &none);
        assert!(detach.is_empty());
        assert_eq!(kill, vec![11, 12, 13, 14]);
    }

    #[test]
    fn materialize_fallback_cwd_uses_existing_worktree_and_never_missing_worktree_host_cwd() {
        let root = tempfile::tempdir().unwrap();
        let existing = root.path().join("worktree");
        std::fs::create_dir(&existing).unwrap();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let missing = root.path().join("missing-worktree");
        let current = root.path().join("current");

        assert_eq!(
            materialize_fallback_cwd(
                existing.to_str().unwrap(),
                Some(current.clone()),
                Some(home.clone()),
            ),
            Some(existing)
        );
        assert_eq!(
            materialize_fallback_cwd(
                missing.to_str().unwrap(),
                Some(current.clone()),
                Some(home.clone()),
            ),
            Some(home.clone()),
            "a missing selected worktree must skip the process cwd"
        );
        assert_eq!(
            materialize_fallback_cwd("", Some(current.clone()), Some(home.clone())),
            Some(current)
        );
    }

    #[test]
    fn spawn_records_time_and_forget_clears_it() {
        // Spawned panes read SHELL; pin it to one that exists, restored on drop.
        let _env = crate::testenv::EnvVarGuard::set(&[("SHELL", "/bin/sh")]);
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        let chrome = layout::compute(80, 24, false, false);

        let id = panes
            .spawn(&thegn_core::config::Config::default(), None, chrome.center)
            .expect("spawn");

        // pane_age returns Some(duration) right after spawn.
        let age = panes.pane_age(id);
        assert!(age.is_some(), "pane_age should be Some after spawn");
        assert!(
            age.unwrap() < std::time::Duration::from_secs(1),
            "age should be near-zero just after spawn"
        );

        // forget_spawn_time removes the entry.
        panes.forget_spawn_time(id);
        assert!(
            panes.pane_age(id).is_none(),
            "pane_age should be None after forget_spawn_time"
        );
    }

    #[test]
    fn pane_age_unknown_id_returns_none() {
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let panes = Panes::new(tx);
        assert!(panes.pane_age(999).is_none());
    }

    #[test]
    fn ephemeral_local_spawn_bypasses_daemon_route() {
        // Pins/drawer/corner spawn through `spawn_argv_env_local`: even with
        // `[daemon]` enabled (the default), they must stay in-process PTYs —
        // a daemon session backing chrome would outlive the UI as an orphan
        // lease nobody reattaches.
        let _env = crate::testenv::EnvVarGuard::set(&[("SHELL", "/bin/sh")]);
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        panes.set_daemon_config(thegn_core::config::DaemonConfig {
            enabled: true,
            socket: "/nonexistent/never.sock".into(),
            ..Default::default()
        });
        let chrome = layout::compute(80, 24, false, false);
        let id = panes
            .spawn_argv_env_local(
                &["/bin/sh".into(), "-c".into(), "true".into()],
                None,
                &[],
                chrome.center,
            )
            .expect("local spawn");
        assert!(
            !panes.table.get(&id).unwrap().is_daemon_backed(),
            "ephemeral panes must stay in-process with the daemon enabled"
        );
    }

    #[test]
    fn scrubbed_git_command_pane_label_is_the_program() {
        let program = std::env::var("SHELL")
            .ok()
            .into_iter()
            .chain(std::env::var("ComSpec"))
            .chain(["/usr/bin/git".to_owned(), "/bin/sh".to_owned()])
            .find(|candidate| std::path::Path::new(candidate).is_file())
            .expect("an existing shell or git executable");
        let argv = [
            "env".to_string(),
            "-u".to_string(),
            "GIT_DIR".to_string(),
            "-u".to_string(),
            "GIT_WORK_TREE".to_string(),
            "--".to_string(),
            program.clone(),
        ];
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1024);
        let mut panes = Panes::new(tx);
        let id = panes
            .spawn_argv_env_local(
                &argv,
                None,
                &[],
                layout::compute(80, 24, false, false).center,
            )
            .expect("wrapped program spawn");
        let expected = std::path::Path::new(&program)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("");
        assert_eq!(panes.table.get(&id).unwrap().program(), expected);
    }

    #[test]
    fn terminal_unknown_backend_with_fail_floor_is_a_typed_halt() {
        let mut cfg = thegn_core::config::Config::default();
        // Host-fallback semantics need a non-sealed profile (name it explicitly).
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::SharedKernel);
        cfg.sandbox.on_floor_miss = thegn_core::config::OnFloorMiss::Fail;

        let error = terminal_launch_spec_for_group(
            &cfg,
            "",
            "nonsense-backend",
            "terminal-missing-backend",
        )
        .expect_err("a missing backend must not produce a host launch spec");
        let halt = error
            .downcast_ref::<crate::agent::SandboxHalt>()
            .expect("missing terminal backend must use the sandbox halt route");
        assert!(
            halt.ask,
            "the halt modal must offer the explicit host opt-out"
        );
        assert_eq!(halt.env_name, "terminal-missing-backend");
        assert!(halt.reason.contains("nonsense-backend"), "{}", halt.reason);
        assert!(halt.reason.contains("floor"), "{}", halt.reason);
        assert!(
            halt.reason
                .contains(thegn_core::sandbox_floor::NO_BACKEND_MARKER),
            "{}",
            halt.reason
        );
    }

    #[test]
    fn terminal_requested_backend_uses_effective_policy_for_fallback_admission() {
        for (enabled, global_backend) in [
            (false, thegn_core::config::SandboxBackend::Bwrap),
            (true, thegn_core::config::SandboxBackend::None),
        ] {
            let mut cfg = thegn_core::config::Config::default();
            cfg.sandbox.enabled = enabled;
            cfg.sandbox.backend = global_backend;
            cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
            let error = terminal_launch_spec_for_group(
                &cfg,
                "",
                "definitely-not-a-backend",
                "terminal-effective-policy",
            )
            .expect_err("requested sandbox must not fall back to host under implicit floor");
            assert!(error.downcast_ref::<crate::agent::SandboxHalt>().is_some());
        }

        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.enabled = false;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        let deliberate_host = terminal_launch_spec_for_group(&cfg, "", "host", "terminal-host")
            .expect("explicit host selection remains available");
        assert_eq!(deliberate_host.backend, "host");
    }

    #[test]
    fn terminal_unknown_backend_with_degrade_floor_is_labelled_degraded() {
        let mut cfg = thegn_core::config::Config::default();
        // Host-fallback semantics need a non-sealed profile (name it explicitly).
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::SharedKernel);
        cfg.sandbox.on_floor_miss = thegn_core::config::OnFloorMiss::Degrade;

        let spec = terminal_launch_spec(&cfg, "", "nonsense-backend")
            .expect("degrade policy keeps the host fallback");
        assert_eq!(spec.backend, "host");
        assert!(spec.degraded);
        assert!(spec.warnings.len() >= 2);
    }

    #[test]
    fn terminal_unknown_backend_without_floor_is_not_silent() {
        let mut cfg = thegn_core::config::Config::default();
        // Host-fallback semantics need a non-sealed profile (name it explicitly).
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
        cfg.sandbox.on_floor_miss = thegn_core::config::OnFloorMiss::Fail;

        let spec = terminal_launch_spec(&cfg, "", "nonsense-backend")
            .expect("off floor keeps the host fallback");
        assert_eq!(spec.backend, "host");
        assert!(spec.degraded);
        assert_eq!(spec.warnings.len(), 1);
        assert!(spec.warnings[0].contains("nonsense-backend"));
    }

    #[test]
    fn admit_terminal_refuses_weaker_wrapped_class_under_fail() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::SharedKernel);
        cfg.sandbox.on_floor_miss = thegn_core::config::OnFloorMiss::Fail;
        let mut warnings = Vec::new();
        assert!(
            admit_terminal(
                &cfg.sandbox,
                "bwrap",
                TerminalOutcome::Wrapped(thegn_core::capabilities::IsolationClass::HostProcess),
                &mut warnings,
            )
            .is_err()
        );

        let mut warnings = Vec::new();
        assert!(
            admit_terminal(
                &cfg.sandbox,
                "podman",
                TerminalOutcome::Wrapped(thegn_core::capabilities::IsolationClass::SharedKernel),
                &mut warnings,
            )
            .is_ok()
        );
        assert!(warnings.is_empty());

        cfg.sandbox.on_floor_miss = thegn_core::config::OnFloorMiss::Degrade;
        let mut warnings = Vec::new();
        assert!(
            admit_terminal(
                &cfg.sandbox,
                "bwrap",
                TerminalOutcome::Wrapped(thegn_core::capabilities::IsolationClass::HostProcess),
                &mut warnings,
            )
            .is_ok()
        );
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn terminal_explicit_host_and_ssh_unchanged_under_fail_floor() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::SharedKernel);
        cfg.sandbox.on_floor_miss = thegn_core::config::OnFloorMiss::Fail;

        for backend in ["", "host", "none"] {
            let spec = terminal_launch_spec(&cfg, "", backend)
                .expect("explicit host choice bypasses terminal admission");
            assert_eq!(spec.backend, "host");
            assert!(!spec.degraded);
            assert!(spec.warnings.is_empty());
        }

        let remote = terminal_launch_spec(&cfg, "ssh user@h", "bwrap")
            .expect("remote transport bypasses local terminal admission");
        assert_eq!(remote.argv[0], "ssh");
        assert_eq!(remote.backend, "host");
        assert!(!remote.degraded);
        assert!(remote.warnings.is_empty());
    }

    #[test]
    fn admit_terminal_returns_the_admitted_class() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);

        let mut warnings = Vec::new();
        let wrapped = admit_terminal(
            &cfg.sandbox,
            "bwrap",
            TerminalOutcome::Wrapped(thegn_core::capabilities::IsolationClass::SharedKernel),
            &mut warnings,
        )
        .unwrap();
        assert_eq!(
            wrapped.class(),
            thegn_core::capabilities::IsolationClass::SharedKernel
        );

        let mut warnings = Vec::new();
        let fallback = admit_terminal(
            &cfg.sandbox,
            "bwrap",
            TerminalOutcome::HostFallback,
            &mut warnings,
        )
        .unwrap();
        assert_eq!(
            fallback.class(),
            thegn_core::capabilities::IsolationClass::HostProcess
        );

        let mut warnings = Vec::new();
        let degraded = admit_terminal(
            &cfg.sandbox,
            "bwrap",
            TerminalOutcome::DegradedToHost,
            &mut warnings,
        )
        .unwrap();
        assert_eq!(
            degraded.class(),
            thegn_core::capabilities::IsolationClass::HostProcess
        );
    }

    #[test]
    fn terminal_local_sandbox_specs_are_built_only_from_an_admission() {
        let source = include_str!("panes.rs");
        let terminal = source
            .split_once("pub(crate) fn terminal_launch_spec(")
            .expect("terminal launch function is present")
            .1
            .split_once("\nfn finish_wrapped_terminal(")
            .expect("terminal launch function has a following helper")
            .0;
        assert_eq!(
            terminal.matches("crate::agent::LaunchSpec {").count(),
            1,
            "{terminal}"
        );
        assert_eq!(
            terminal.matches("admitted_terminal_spec(").count(),
            3,
            "{terminal}"
        );
    }

    #[test]
    fn wrapped_terminal_carries_dns_only_note_without_degrading() {
        let wrapped = WrappedShell {
            argv: vec!["bwrap".into()],
            secret_env_file: None,
            isolation: thegn_core::capabilities::IsolationClass::SharedKernel,
            network_note: Some("network_allow/network_block are advisory".into()),
        };
        let mut warnings = Vec::new();
        let degraded = finish_wrapped_terminal(&wrapped, &mut warnings);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("are advisory"))
        );
        assert!(!degraded);

        let mut admit_warnings = vec!["sandbox admission warning".to_string()];
        let degraded = finish_wrapped_terminal(&wrapped, &mut admit_warnings);
        assert!(degraded);
        assert_eq!(admit_warnings.len(), 2);
        assert!(
            admit_warnings
                .iter()
                .any(|warning| warning == "sandbox admission warning")
        );
        assert!(
            admit_warnings
                .iter()
                .any(|warning| warning.contains("are advisory"))
        );

        let no_note_wrapped = WrappedShell {
            argv: vec!["bwrap".into()],
            secret_env_file: None,
            isolation: thegn_core::capabilities::IsolationClass::SharedKernel,
            network_note: None,
        };
        let mut no_note_warnings = Vec::new();
        let no_note_degraded = finish_wrapped_terminal(&no_note_wrapped, &mut no_note_warnings);
        assert!(no_note_warnings.is_empty());
        assert!(!no_note_degraded);
    }
}
