//! Loop-side side effects extracted from `run.rs` (god-file ratchet): spawning a
//! command into a pane/tab, opening a URL in the browser, and the CI action
//! dispatch (AV group) behind the CI badge overlay (`DetailOutcome::Act`) and
//! the panel's `Section::Ci` action keys — drill into a run, open it, re-run,
//! cancel. The event loop hands its mutable state in via [`CiActionCtx`] so the
//! loop keeps only thin call sites.

use termwiz::input::{KeyCode, Modifiers};
use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc::UnboundedSender;

use crate::diff_view::{DiffView, DiffViewData, DiffViewOutcome};
use crate::pr_view::{PrView, PrViewData, PrViewOutcome};

use crate::chrome::FrameModel;
use crate::compositor::Rect;
use crate::detail::DetailAction;
use crate::focus::{FocusState, Zone};
use crate::hydrate::{RefreshKind, active_tab_path};
use crate::panes::{Panes, tool_drawer_argv};
use crate::run::SidebarState;
use crate::session::Session;
use thegn_core::store::{CacheStore, NotificationStore};

fn split_pane_at(tab: &mut crate::session::Tab, pane: u32, new: u32) -> bool {
    let op = crate::session::SessionOp::SplitPane {
        pane,
        dir: crate::center::Dir::Row,
        new,
    };
    tab.apply_op(&op)
}

/// Spawn `command` into a brand-new tab in the active group.
pub(crate) fn open_command_tab(
    session: &mut Session,
    panes: &mut Panes,
    command: &str,
    cwd: Option<&std::path::Path>,
    center: Rect,
) {
    let _ = open_command_tab_id(session, panes, command, cwd, center);
}

/// Spawn structured argv into a brand-new tab in the active group.
pub(crate) fn open_argv_tab(
    session: &mut Session,
    panes: &mut Panes,
    argv: &[String],
    cwd: Option<&std::path::Path>,
    center: Rect,
) -> bool {
    let Ok(id) = panes.spawn_argv(argv, cwd, center) else {
        return false;
    };
    if let Some(group) = session.active_group_mut() {
        group.add_tab();
        if let Some(tab) = group.active_tab_mut() {
            tab.center = crate::center::CenterTree::Leaf(id);
            tab.focus_pane(id);
            return true;
        }
    }
    panes.table.remove(&id);
    false
}

/// Forward a custom Git command to the pane spawn chokepoint. Local PTYs start
/// from `env_clear()` and the `host_base_env()` allowlist, `main` scrubs the
/// process environment before threads start, and the spawn chokepoint filters
/// Git selectors from caller env. Remote commands scrub them in the shell built
/// by `GitLoc::interactive_argv`.
pub(crate) fn open_custom_git_argv_tab(
    session: &mut Session,
    panes: &mut Panes,
    argv: &[String],
    cwd: Option<&std::path::Path>,
    center: Rect,
) -> bool {
    open_argv_tab(session, panes, argv, cwd, center)
}

/// [`open_command_tab`], returning the spawned pane's id (the onboarding
/// wizard watches its login/agent tab for exit).
pub(crate) fn open_command_tab_id(
    session: &mut Session,
    panes: &mut Panes,
    command: &str,
    cwd: Option<&std::path::Path>,
    center: Rect,
) -> Option<u32> {
    let argv = tool_drawer_argv(command);
    let Ok(id) = panes.spawn_argv(&argv, cwd, center) else {
        return None;
    };
    if let Some(g) = session.active_group_mut() {
        g.add_tab();
        if let Some(tab) = g.active_tab_mut() {
            tab.center = crate::center::CenterTree::Leaf(id);
            tab.focus_pane(id);
            return Some(id);
        }
    }
    panes.table.remove(&id);
    None
}

/// Spawn `command` into a new split beside the focused center pane.
pub(crate) fn open_command_pane(
    session: &mut Session,
    panes: &mut Panes,
    _focused: u32,
    command: &str,
    cwd: Option<&std::path::Path>,
    center: Rect,
) {
    let argv = tool_drawer_argv(command);
    let _ = open_argv_split(session, panes, &argv, cwd, center);
}

/// Spawn structured argv into a split beside the focused center pane (the
/// argv twin of `open_command_pane`, for callers whose command line must not
/// be `exec`-prefixed). Returns whether a pane was placed.
pub(crate) fn open_argv_split(
    session: &mut Session,
    panes: &mut Panes,
    argv: &[String],
    cwd: Option<&std::path::Path>,
    center: Rect,
) -> bool {
    let Ok(id) = panes.spawn_argv(argv, cwd, center) else {
        return false;
    };
    if let Some(tab) = session.active_tab_mut()
        && tab.split_focused(crate::center::Dir::Row, id)
    {
        return true;
    }
    panes.table.remove(&id);
    false
}

/// How a `[[actions]] run = "…"` entry launches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShellActionLaunch {
    /// A visible pane running this argv (`floating = true`, the default), so
    /// interactive tools like `lazygit` get a terminal.
    Pane(Vec<String>),
    /// A detached, reaped background process with null stdio
    /// (`floating = false`).
    Background(Vec<String>),
}

/// Result of carrying a planned shell action through its real host dispatch.
pub(crate) enum ShellActionDispatch {
    Pane(
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "the event loop only needs the placement; tests assert the pane id"
            )
        )]
        u32,
    ),
    Background,
    Failed,
}

/// Dispatch a custom shell action to its configured placement. Kept as one
/// host chokepoint so the event loop and regression tests exercise the same
/// pane/background behavior.
pub(crate) fn dispatch_shell_action(
    launch: ShellActionLaunch,
    session: &mut Session,
    panes: &mut Panes,
    cwd: Option<&std::path::Path>,
    center: Rect,
) -> ShellActionDispatch {
    match launch {
        ShellActionLaunch::Pane(argv) => {
            if open_argv_split(session, panes, &argv, cwd, center) {
                return session
                    .active_tab()
                    .map(|tab| ShellActionDispatch::Pane(tab.focused_pane))
                    .unwrap_or(ShellActionDispatch::Failed);
            }
            ShellActionDispatch::Failed
        }
        ShellActionLaunch::Background(argv) => {
            if spawn_detached_reaped(detached_argv_command(&argv, cwd)) {
                ShellActionDispatch::Background
            } else {
                ShellActionDispatch::Failed
            }
        }
    }
}

/// Plan a shell custom action from its `floating` / `close_on_exit` flags.
/// With `close_on_exit = false` the pane is held open after the command ends
/// (its exit status shown, Enter closes it).
pub(crate) fn shell_action_launch(
    shell: &str,
    run: &str,
    floating: bool,
    close_on_exit: bool,
) -> ShellActionLaunch {
    if !floating {
        return ShellActionLaunch::Background(thegn_core::shellinv::run_argv(shell, run));
    }
    if close_on_exit {
        return ShellActionLaunch::Pane(thegn_core::shellinv::run_argv(shell, run));
    }
    use thegn_core::shellinv::ShellFlavor;
    let line = match thegn_core::shellinv::flavor_of(shell) {
        ShellFlavor::Posix => {
            return ShellActionLaunch::Pane(vec![
                "/bin/sh".into(),
                "-c".into(),
                "\"$0\" -lc \"$1\"; printf '\\n[exited %s - press Enter to close] ' \"$?\"; read -r _"
                    .into(),
                shell.into(),
                run.into(),
            ]);
        }
        ShellFlavor::Pwsh => format!(
            "& {{ {} }}; $thegnStatus = $LASTEXITCODE; Write-Host \"`n[exited $thegnStatus - press Enter to close]\"; [void](Read-Host)",
            run
        ),
        ShellFlavor::Cmd => format!(
            "{} & call echo([exited %%errorlevel%% - press Enter to close] & set /p= ",
            run
        ),
    };
    let argv = thegn_core::shellinv::run_argv(shell, &line);
    ShellActionLaunch::Pane(argv)
}

/// A command that runs the shell line `command` detached from the TUI: stdio
/// is nulled so the child's output (or a `sh: …: not found`) can never paint
/// over the frame, mirroring `ide_handoff`'s external launch.
pub(crate) fn detached_shell_command(
    command: &str,
    cwd: Option<&std::path::Path>,
) -> std::process::Command {
    let argv = thegn_core::shellinv::run_argv(&thegn_core::util::shell(), command);
    detached_argv_command(&argv, cwd)
}

/// `detached_shell_command` for an already-built argv.
pub(crate) fn detached_argv_command(
    argv: &[String],
    cwd: Option<&std::path::Path>,
) -> std::process::Command {
    let mut c = std::process::Command::new(&argv[0]);
    c.args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    c
}

/// Spawn structured argv into a split beside the focused center pane.
pub(crate) fn open_argv_pane(
    session: &mut Session,
    panes: &mut Panes,
    focused: u32,
    argv: &[String],
    cwd: Option<&std::path::Path>,
    center: Rect,
) -> bool {
    let Ok(id) = panes.spawn_argv(argv, cwd, center) else {
        return false;
    };
    if let Some(tab) = session.active_tab_mut()
        && split_pane_at(tab, focused, id)
    {
        return true;
    }
    panes.table.remove(&id);
    false
}

/// Handle a private `OSC 5379` control message the drawer's file manager
/// emitted on its own PTY (see [`thegn_core::file_manager::DrawerCmd`]). This is
/// how the drawer drives the host chrome while the manager keeps ownership of
/// every keystroke, so the loop never has to intercept — and mis-steal —
/// `q`/`Esc` from the manager's inputs. The caller marks the frame for relayout.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_drawer_command(
    cmd: thegn_core::file_manager::DrawerCmd,
    session: &mut Session,
    panes: &mut Panes,
    drawer_runtime: &mut crate::run::DrawerRuntime,
    focus: &mut FocusState,
    model: &mut FrameModel,
    sb: &mut SidebarState,
    cfg: &thegn_core::config::Config,
    center: Rect,
) {
    match cmd {
        thegn_core::file_manager::DrawerCmd::Close => {
            // Hide to the keep-alive pool (position survives reopen); hand the
            // keyboard back to the center.
            if let Some(dir) = crate::run::active_cwd(session) {
                drawer_runtime.close_visible(cfg, &dir, panes, center);
            }
            if focus.drawer() {
                focus.zone = Zone::Center;
            }
        }
        thegn_core::file_manager::DrawerCmd::Editor(path) => {
            // Open the manager's hovered file in a fresh center editor tab (via
            // the editor seam), reusing the same invocation every panel open
            // path uses. The drawer stays live. The editor seam builds a shell
            // line from a `&str`, so a non-UTF-8 name is refused with a log
            // line rather than opened under a lossily-renamed path.
            let Some(path) = path.to_str() else {
                tracing::warn!(
                    target: "thegn::drawer",
                    "drawer asked to open a non-UTF-8 path {path:?}; the editor seam cannot launch it"
                );
                return;
            };
            let cwd = crate::run::active_cwd(session);
            if crate::panel_util::open_editor(
                session,
                panes,
                cfg,
                path,
                None,
                cwd.as_deref(),
                center,
                None,
            ) {
                focus.zone = Zone::Center;
            }
            crate::run::refresh_tab_model(model, session, sb);
        }
    }
}

/// The single background reaper. Send it a `Child` and it is waited on.
///
/// **One thread for the whole process, not one per child** (THE-448). The
/// previous version spawned a thread that blocked in `child.wait()` for the
/// child's entire lifetime — fine for `xdg-open`, which exits in milliseconds,
/// and a permanently parked thread for anything that does not, such as a browser
/// or an editor window left open all session.
///
/// It must also cost nothing when there is nothing to reap, which is why it
/// **blocks on `recv()` while it holds no children** rather than polling a timer
/// forever. Only once it is holding something does it poll, and it backs off as
/// it waits: helpers overwhelmingly exit at once, so the first short poll
/// catches almost everything, and the backoff keeps a long-lived child from
/// costing a wake every interval for hours.
///
/// Not a `SIGCHLD` handler: that would reap children other code is waiting on
/// (the PTY panes in `pane_pty`, the gate subprocesses in `integrate`), turning
/// their `wait()` into an error.
fn reaper() -> &'static std::sync::mpsc::Sender<std::process::Child> {
    /// First poll after a child arrives. Short, because `xdg-open`/`open` hand
    /// off and exit immediately.
    const POLL_MIN: std::time::Duration = std::time::Duration::from_millis(100);
    /// Ceiling for the backoff. A browser window open all afternoon costs two
    /// wakes a minute, not one every tenth of a second.
    const POLL_MAX: std::time::Duration = std::time::Duration::from_secs(30);

    static TX: std::sync::OnceLock<std::sync::mpsc::Sender<std::process::Child>> =
        std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<std::process::Child>();
        let spawned = thegn_core::thread_name::try_spawn_named("thegn-reaper", move || {
            // Housekeeping, so it stays off the performance cores on Apple
            // silicon (CLAUDE.md: a new long-lived thread must declare one).
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
            let mut held: Vec<std::process::Child> = Vec::new();
            let mut poll = POLL_MIN;
            loop {
                if held.is_empty() {
                    // Nothing owed: block. No timer, no wake, no cost.
                    match rx.recv() {
                        Ok(child) => {
                            held.push(child);
                            poll = POLL_MIN;
                        }
                        // Sender is 'static, so this only happens at
                        // teardown; nothing is held, so just stop.
                        Err(_) => return,
                    }
                } else {
                    match rx.recv_timeout(poll) {
                        Ok(child) => {
                            held.push(child);
                            poll = POLL_MIN;
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        // No more work can arrive, but what we hold is still
                        // owed a wait — keep reaping until it is all gone.
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            while !held.is_empty() {
                                held.retain_mut(|c| !matches!(c.try_wait(), Ok(Some(_)) | Err(_)));
                                if !held.is_empty() {
                                    std::thread::sleep(poll);
                                }
                            }
                            return;
                        }
                    }
                    let before = held.len();
                    // `Err` drops the handle too: a child we cannot query is
                    // one we can never reap, and holding it forever would
                    // leak the slot instead of the process.
                    held.retain_mut(|c| !matches!(c.try_wait(), Ok(Some(_)) | Err(_)));
                    // Back off only while nothing is happening; any reap or
                    // arrival means more is likely imminent.
                    poll = if held.len() == before {
                        (poll * 2).min(POLL_MAX)
                    } else {
                        POLL_MIN
                    };
                }
            }
        })
        .is_ok();
        if !spawned {
            tracing::warn!(
                target: "thegn::actions",
                "could not start the child reaper; detached helpers will not be waited on"
            );
        }
        tx
    })
}

/// Spawn `cmd` fully detached and hand its `Child` to the shared reaper
/// (audit run.rs:13296). thegn is long-lived; without the wait, every
/// short-lived helper (xdg-open, external editor, profile window) that exits
/// would leave a `<defunct>` zombie for the rest of the session, since Rust
/// drops `Child` without reaping and the host installs no global SIGCHLD
/// handler. Returns whether the spawn itself succeeded.
pub(crate) fn spawn_detached_reaped(cmd: std::process::Command) -> bool {
    spawn_detached_reaped_with(cmd, reaper())
}

/// Testable core: the reaper channel is a parameter so a test can own one.
fn spawn_detached_reaped_with(
    mut cmd: std::process::Command,
    reaper: &std::sync::mpsc::Sender<std::process::Child>,
) -> bool {
    match cmd.spawn() {
        Ok(child) => {
            // best-effort: a gone reaper means the thread failed to start, which
            // is already warned about; the spawn itself still succeeded.
            let _ = reaper.send(child);
            true
        }
        Err(_) => false,
    }
}

/// Why an external URL was not opened. Carries no URL text (status lines are
/// shown and logged; a URL may embed a token).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenError {
    Url(thegn_core::url_launch::UrlRejection),
    Template(thegn_core::url_launch::TemplateError),
    /// Every candidate command failed to spawn.
    Spawn,
}

impl OpenError {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Url(r) => r.label(),
            Self::Template(e) => e.label(),
            Self::Spawn => "could not start a browser",
        }
    }
}

/// The OS "open this URL" argv template (URL appended by `build_argv`): `open`
/// on macOS, `rundll32 url.dll,FileProtocolHandler` on Windows (the URL is one
/// argv element; `explorer` parses commas in its argument as switch
/// separators, which an untrusted URL could abuse), `xdg-open` elsewhere.
fn os_opener() -> Vec<String> {
    os_opener_for(if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "other"
    })
}

/// Pure argv builder behind [`os_opener`], keyed by a platform tag.
fn os_opener_for(platform: &str) -> Vec<String> {
    let argv: &[&str] = match platform {
        "macos" => &["open"],
        "windows" => &["rundll32", "url.dll,FileProtocolHandler"],
        _ => &["xdg-open"],
    };
    argv.iter().map(|s| (*s).to_string()).collect()
}

/// Ordered argv templates to try. An explicit `browser` (`[forward] browser`)
/// is one command and is final; otherwise `$BROWSER` (colon-separated fallbacks,
/// `%s` placeholder, arguments, no shell), then the OS opener. A malformed
/// `$BROWSER` is ignored in favor of the OS opener.
fn opener_candidates(
    browser: &str,
    env_browser: Option<&str>,
) -> Result<Vec<Vec<String>>, OpenError> {
    use thegn_core::url_launch as ul;
    let browser = browser.trim();
    if !browser.is_empty() {
        return Ok(vec![
            ul::parse_single(browser).map_err(OpenError::Template)?,
        ]);
    }
    let mut c = match env_browser {
        Some(b) => match ul::parse_candidates(b) {
            Ok(candidates) => candidates,
            Err(error) => {
                tracing::warn!(
                    error = error.label(),
                    "ignoring malformed $BROWSER command; using the OS opener"
                );
                Vec::new()
            }
        },
        None => Vec::new(),
    };
    c.push(os_opener());
    Ok(c)
}

/// Open `url` (validated: bounded http/https only) with the explicit `browser`
/// command, or `$BROWSER`/the OS opener when it is empty. Returns `Ok` only once
/// a child has actually been spawned; callers must not report "Opened" otherwise.
pub(crate) fn open_url_with(url: &str, browser: &str) -> Result<(), OpenError> {
    let url = thegn_core::url_launch::normalize_url(url).map_err(OpenError::Url)?;
    let env = std::env::var("BROWSER").ok();
    for tpl in opener_candidates(browser, env.as_deref())? {
        let argv = thegn_core::url_launch::build_argv(&tpl, &url);
        let Some((prog, args)) = argv.split_first() else {
            continue;
        };
        let mut cmd = std::process::Command::new(prog);
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if spawn_detached_reaped(cmd) {
            return Ok(());
        }
    }
    Err(OpenError::Spawn)
}

/// Open a URL in the system browser, fully detached (no `gh`/toolchain needed).
/// `[forward] browser` applies only to the forward surfaces (`open_url_with`).
pub(crate) fn open_url_detached(url: &str) -> Result<(), OpenError> {
    open_url_with(url, "")
}

/// Status line for an open attempt: `ok` on success, the truthful failure
/// otherwise.
pub(crate) fn open_status(result: Result<(), OpenError>, ok: impl FnOnce() -> String) -> String {
    match result {
        Ok(()) => ok(),
        Err(e) => format!("Could not open link: {}", e.label()),
    }
}

/// Map the CI popup's `r`/`R` keys to a scope the provider supports.
///
/// `r` prefers failed-only and can fall back to a combined failed-and-canceled
/// retry; `R` requires support for rerunning every job.
pub(crate) fn ci_rerun_scope(
    caps: &thegn_core::ci::CiCaps,
    failed: bool,
) -> Result<(thegn_core::ci::RerunScope, Option<&'static str>), &'static str> {
    if failed {
        if caps.supports(thegn_core::ci::RerunScope::Failed) {
            return Ok((thegn_core::ci::RerunScope::Failed, None));
        }
        if caps.supports(thegn_core::ci::RerunScope::FailedOrCanceled) {
            return Ok((
                thegn_core::ci::RerunScope::FailedOrCanceled,
                Some("ci: this provider retries failed and canceled jobs together"),
            ));
        }
        return Err("ci: this provider can't re-run failed jobs");
    }
    if caps.supports(thegn_core::ci::RerunScope::All) {
        return Ok((thegn_core::ci::RerunScope::All, None));
    }
    if caps.supports(thegn_core::ci::RerunScope::FailedOrCanceled) {
        return Err(
            "ci: this provider can't re-run every job — r retries its failed and canceled jobs",
        );
    }
    Err("ci: this provider can't re-run runs")
}

const CI_ACTION_NOT_STARTED_MESSAGE: &str =
    "ci: another CI action is running (or thegn is quitting); CI action not started";

/// Run a CI mutation (trigger / rerun / cancel) off the loop, then pulse a CI
/// refresh so the badge + panel repaint. The provider is resolved inside the blocking task;
/// ops it can't perform are declined with a warning (mirrors `cmd::ci`, keeping
/// the provider the single authority on capabilities). Non-mutation actions are
/// ignored here — they're handled inline on the loop.
pub(crate) fn spawn_ci_action(
    session: &Session,
    cfg: &thegn_core::config::CiConfig,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    action: DetailAction,
) {
    let wt = active_tab_path(session);
    let cfg = cfg.clone();
    let tx = refresh_tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        let Some(mutation) = crate::ci_refresh::begin_ci_mutation() else {
            thegn_core::msg::warn(CI_ACTION_NOT_STARTED_MESSAGE);
            return;
        };
        let loc = match thegn_core::remote::GitLoc::for_worktree_op(&wt, "ci action") {
            Ok(loc) => loc,
            Err(error) => {
                thegn_core::msg::warn(&error);
                return;
            }
        };
        let Some(client) = thegn_svc::ci::provider_for_cancellable(&loc, &cfg, mutation.cancel())
        else {
            thegn_core::msg::warn("ci: no provider for this worktree");
            return;
        };
        let caps = client.caps();
        let res = match action {
            DetailAction::CiTrigger { workflow } => {
                if !caps.trigger {
                    thegn_core::msg::warn("ci: this provider can't trigger workflows");
                    return;
                }
                if let Err(error) = thegn_svc::ci::validate_workflow_selector(&workflow) {
                    thegn_core::msg::warn(&format!("ci: invalid workflow selector: {error}"));
                    return;
                }
                client.trigger(&loc, &workflow, &[])
            }
            DetailAction::CiRerun { run_id, failed } => {
                let (scope, note) = match ci_rerun_scope(&caps, failed) {
                    Ok(choice) => choice,
                    Err(message) => {
                        thegn_core::msg::warn(message);
                        return;
                    }
                };
                if let Some(note) = note {
                    thegn_core::msg::info(note);
                }
                client.rerun(&loc, &run_id, scope)
            }
            DetailAction::CiCancel { run_id } => {
                if !caps.cancel {
                    thegn_core::msg::warn("ci: this provider can't cancel runs");
                    return;
                }
                client.cancel(&loc, &run_id)
            }
            // OpenUrl / RunCommand never reach here (handled on the loop).
            _ => return,
        };
        if let Err(e) = res {
            thegn_core::msg::warn(&format!("ci action failed: {e}"));
        }
        // Forced: the user just mutated a run, so the ttl guard must not
        // swallow the follow-up refetch.
        if tx.send(RefreshKind::Ci { force: true }).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

struct CiDetailRequest {
    worktree: std::path::PathBuf,
    cfg: thegn_core::config::CiConfig,
    refresh_tx: UnboundedSender<RefreshKind>,
    waker: TerminalWaker,
    run: thegn_core::ci::CiRun,
    generation: Option<crate::hydrate_schedule::ScheduleFence>,
    token: crate::ci_flight::FlightToken,
}

#[derive(Default)]
struct CiDetailCoordinator {
    flight: crate::ci_flight::CiFlight,
    queued: Option<CiDetailRequest>,
}

static CI_DETAIL_FLIGHT: std::sync::Mutex<CiDetailCoordinator> =
    std::sync::Mutex::new(CiDetailCoordinator {
        flight: crate::ci_flight::CiFlight {
            running: None,
            queued: None,
        },
        queued: None,
    });

fn submit_ci_detail(request: CiDetailRequest) {
    let mut coordinator = CI_DETAIL_FLIGHT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match coordinator.flight.submit(request.token.clone()) {
        crate::ci_flight::FlightAdmission::Started => {
            drop(coordinator);
            spawn_ci_detail_worker(request);
        }
        crate::ci_flight::FlightAdmission::Busy => {
            tracing::debug!(
                target: "thegn::ci",
                run = %request.run.id,
                "CI run detail fetch already in flight; busy"
            );
        }
        crate::ci_flight::FlightAdmission::Queued => {
            coordinator.queued = Some(request);
        }
    }
}

fn spawn_ci_detail_worker(mut request: CiDetailRequest) {
    thegn_core::thread_name::spawn_named("thegn-ci-detail", move || {
        loop {
            let _guard = CiDetailFlightGuard {
                cancel: std::sync::Arc::clone(&request.token.cancel),
            };
            run_ci_detail_request(&request);
            let next = {
                let mut coordinator = CI_DETAIL_FLIGHT
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                coordinator.flight.finish().and_then(|token| {
                    coordinator.queued.take().map(|mut next| {
                        next.token = token;
                        next
                    })
                })
            };
            let Some(next) = next else {
                return;
            };
            request = next;
        }
    });
}

struct CiDetailFlightGuard {
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for CiDetailFlightGuard {
    fn drop(&mut self) {
        let mut coordinator = CI_DETAIL_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if coordinator
            .flight
            .running
            .as_ref()
            .is_some_and(|running| std::sync::Arc::ptr_eq(&running.cancel, &self.cancel))
        {
            coordinator.flight.clear();
            coordinator.queued = None;
        }
    }
}

fn ci_detail_flight_key(
    worktree: &std::path::Path,
    run_id: &str,
    generation: Option<crate::hydrate_schedule::ScheduleFence>,
) -> crate::ci_flight::FlightKey {
    crate::ci_flight::FlightKey {
        active_path: Some(worktree.to_string_lossy().into_owned()),
        run_id: Some(run_id.to_owned()),
        kind: crate::ci_flight::FlightKind::RunDetail,
        generation: generation.as_ref().map(|(_, value)| *value),
    }
}

/// Wall-clock budget for one run-detail drill's provider log fetches: the same
/// as the refresh ingest wall (`crate::ci_refresh::MAX_LOG_INGEST_WALL`). Past
/// it no further `logs` call starts; cached entries are still served.
const CI_DETAIL_WALL: std::time::Duration = std::time::Duration::from_secs(120);

/// A provider can report a very large matrix. Keep detail responsive and
/// predictable by inspecting only a bounded failed-job batch.
const CI_DETAIL_MAX_LOG_JOBS: usize = 16;

/// Cache lookup for one failed job: `Some` only for an entry that is current
/// evidence for this run (sha, finish time, provider context, attempt).
type DrillCachedLog<'a> =
    dyn Fn(&thegn_core::ci::CiJob) -> Option<thegn_core::ci_log::CiLogEntry> + 'a;

/// Turns a freshly fetched provider log into a bounded, redacted entry (and
/// writes it back to the cache when that is allowed).
type DrillFreshLog<'a> =
    dyn Fn(&thegn_core::ci::CiJob, thegn_core::ci::CiLog) -> thegn_core::ci_log::CiLogEntry + 'a;

struct DrillLogParams<'a> {
    client: Option<&'a dyn thegn_svc::ci::CiProvider>,
    loc: &'a thegn_core::remote::GitLoc,
    run_id: &'a str,
    jobs: &'a [&'a thegn_core::ci::CiJob],
    cached: &'a DrillCachedLog<'a>,
    fresh: &'a DrillFreshLog<'a>,
    deadline: std::time::Instant,
    cancel: &'a std::sync::atomic::AtomicBool,
    log_tail_lines: usize,
    log_max_bytes: usize,
}

#[derive(Default)]
struct DrillLogs {
    log_tail: Vec<String>,
    log_summary: Option<String>,
    log_entries: Vec<thegn_core::ci_log::CiLogEntry>,
    /// The flight token was cancelled between jobs; deliver nothing.
    cancelled: bool,
}

/// Gather the failed jobs' log tails for the drill. Cached entries are served
/// first and at any time; a provider `logs` call starts only before
/// `deadline` and while the flight is not cancelled. A summary line reports
/// served logs when jobs are skipped by a limit or an unsuccessful fetch.
fn collect_drill_logs(params: &DrillLogParams<'_>) -> DrillLogs {
    use std::sync::atomic::Ordering;
    let total = params.jobs.len();
    let mut out = DrillLogs::default();
    let mut time_limited = false;
    let mut served = 0;
    for &job in params.jobs.iter().take(CI_DETAIL_MAX_LOG_JOBS) {
        if params.cancel.load(Ordering::Relaxed) {
            out.cancelled = true;
            return out;
        }
        let entry = match (params.cached)(job) {
            Some(entry) => Some(entry),
            None if std::time::Instant::now() >= params.deadline => {
                time_limited = true;
                None
            }
            None => params.client.and_then(|client| {
                let log = client.logs(params.loc, params.run_id, &job.id).ok()?;
                Some((params.fresh)(job, log))
            }),
        };
        if let Some(mut entry) = entry {
            served += 1;
            let (text, truncated) = thegn_core::ci_log::served_window(
                &entry.text,
                None,
                params.log_tail_lines,
                params.log_max_bytes,
            );
            entry.text = text;
            entry.truncated |= truncated;
            entry.redacted = true;
            out.log_tail.push(format!(
                "\u{2500}\u{2500} {} \u{2500}\u{2500}",
                entry.job_name
            ));
            out.log_tail.extend(entry.text.lines().map(str::to_string));
            out.log_entries.push(entry);
        }
    }
    if served < total || total > CI_DETAIL_MAX_LOG_JOBS {
        let reason = match (time_limited, total > CI_DETAIL_MAX_LOG_JOBS) {
            (true, true) => "time and job limits",
            (true, false) => "time limit",
            (false, true) => "job limit",
            (false, false) => "unavailable logs",
        };
        out.log_summary = Some(format!(
            "\u{2500}\u{2500} served logs for {served} of {total} failed jobs ({reason}) \u{2500}\u{2500}"
        ));
    }
    out
}

/// Quit path (`crate::quit_cancel::signal_all`): cancel the running and the
/// queued run-detail drill so their provider children are killed, and drop
/// the queued request so no further drill starts. No wait: the drill holds no
/// quit latch, and quit detaches after its own grace.
pub(crate) fn cancel_ci_detail_for_shutdown() {
    use std::sync::atomic::Ordering;
    let mut coordinator = CI_DETAIL_FLIGHT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for token in coordinator
        .flight
        .running
        .iter()
        .chain(coordinator.flight.queued.iter())
    {
        token.cancel.store(true, Ordering::Relaxed);
    }
    if let Some(queued) = coordinator.queued.take() {
        queued.token.cancel.store(true, Ordering::Relaxed);
    }
    coordinator.flight.queued = None;
}

/// Fetch a CI run's full detail (jobs/steps) + the failing jobs' log tails off
/// the loop, then deliver them into the live modal overlay via a
/// `RefreshKind::CiDetail` on the refresh channel (applied by
/// `crate::detail::apply_ci_detail`). The header already painted from the cached
/// run; this fills the drill. On any fetch error we fall back to the cached run
/// so the modal still shows the header rather than crashing or spawning a pane.
/// At most one drill fetch runs at a time. A repeat for the same worktree/run
/// is reported busy; a different run supersedes the active fetch and is handed
/// off when that fetch finishes.
pub(crate) fn spawn_ci_detail(
    worktree: std::path::PathBuf,
    cfg: &thegn_core::config::CiConfig,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    run: thegn_core::ci::CiRun,
    generation: Option<crate::hydrate_schedule::ScheduleFence>,
) {
    let token = crate::ci_flight::FlightToken {
        key: ci_detail_flight_key(worktree.as_path(), &run.id, generation.clone()),
        force: false,
        cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    submit_ci_detail(CiDetailRequest {
        worktree,
        cfg: cfg.clone(),
        refresh_tx: refresh_tx.clone(),
        waker: waker.clone(),
        run,
        generation,
        token,
    });
}

fn run_ci_detail_request(request: &CiDetailRequest) {
    use thegn_core::ci::CiState;
    let wt = &request.worktree;
    let cfg = &request.cfg;
    let tx = &request.refresh_tx;
    let waker = &request.waker;
    let run = &request.run;
    let generation = &request.generation;
    if request
        .token
        .cancel
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return;
    }
    let deadline = std::time::Instant::now() + CI_DETAIL_WALL;
    let loc = thegn_core::remote::GitLoc::for_worktree(wt.as_path());
    let key = thegn_core::remote::GitLoc::worktree_cache_key(wt.as_path());
    let db = thegn_core::db::Db::open().ok();
    // The cancellable constructor wires the flight token into every provider
    // subprocess, so a superseding drill or quit kills the in-flight child
    // within one poll instead of waiting for its own timeout.
    let (client, context) = thegn_svc::ci::provider_and_context_for_cancellable(
        &loc,
        cfg,
        std::sync::Arc::clone(&request.token.cancel),
    )
    .map(|(client, context)| (Some(client), context))
    .unwrap_or((None, None));
    // Full run (jobs/steps); on error keep the cached run so the header stays.
    let (detail, discarded_jobs, incomplete, detail_error) = match client.as_ref() {
        Some(c) => match c.run_detail(&loc, &run.id) {
            Ok(detail) => (
                detail.run,
                detail.discarded_jobs,
                detail.incomplete.map(|incomplete| incomplete.reason()),
                None,
            ),
            Err(error) => ((*run).clone(), 0, None, Some(error.to_string())),
        },
        None => (
            (*run).clone(),
            0,
            None,
            Some("no CI provider for this worktree".to_string()),
        ),
    };
    // `log_cache_runs = 0` is the explicit privacy/IO opt-out: refresh
    // ingestion, CLI, and control already honor it, so the interactive
    // drill must not bypass it by fetching provider logs on a cache miss.
    if cfg.log_cache_runs == 0 || detail_error.is_some() {
        let payload = crate::detail::CiDetailPayload {
            run: detail,
            origin: wt.to_path_buf(),
            discarded_jobs,
            incomplete,
            detail_error,
            log_tail: Vec::new(),
            log_summary: None,
            log_entries: Vec::new(),
        };
        if let Some(result) = crate::hydrate_schedule::scheduled_delivery(
            generation.as_ref(),
            RefreshKind::CiDetail(Box::new(payload)),
        ) && tx.send(result).is_ok()
        {
            let _ = waker.wake();
        }
        return;
    }
    // Read the cache before asking the provider.  A cache miss is fetched
    // in this blocking lane and written back through CiLogEntry, which
    // applies the same byte/line bounds and redaction as refresh ingestion.
    let failing: Vec<&thegn_core::ci::CiJob> = detail
        .jobs
        .iter()
        .filter(|j| j.state == CiState::Fail)
        .collect();
    let detail_id = detail.id.clone();
    let detail_sha = detail.sha.clone();
    let detail_attempt = detail.attempt;
    let cached = |job: &thegn_core::ci::CiJob| -> Option<thegn_core::ci_log::CiLogEntry> {
        if cfg.log_cache_runs == 0 {
            return None;
        }
        let db = db.as_ref()?;
        let entry = db.get_ci_log(&key, &detail_id, &job.id).ok().flatten()?;
        (thegn_core::ci_log::cached_log_is_evidence_for(
            &entry,
            &detail_sha,
            job.finished_at.as_deref(),
        ) && crate::ci_refresh::context_row_current(&entry.context, context.as_deref())
            && thegn_core::ci_log::cached_log_attempt_matches(&entry, detail_attempt))
        .then_some(entry)
    };
    let fresh = |job: &thegn_core::ci::CiJob,
                 log: thegn_core::ci::CiLog|
     -> thegn_core::ci_log::CiLogEntry {
        let mut entry = thegn_core::ci_log::CiLogEntry::new(
            &key,
            &detail_id,
            &job.id,
            &job.name,
            &log.text,
            cfg.log_tail_lines
                .min(thegn_core::ci_log::HARD_MAX_LOG_LINES),
            cfg.log_max_bytes
                .min(thegn_core::ci_log::HARD_MAX_LOG_BYTES),
            thegn_core::util::now(),
        );
        entry.truncated |= log.truncated;
        entry.head_sha = detail_sha.clone();
        entry.attempt = detail_attempt;
        entry.context = context.clone().unwrap_or_default();
        if cfg.log_cache_runs > 0
            && thegn_core::ci_log::cacheable_log_entry(&entry)
            && let Some(db) = db.as_ref()
            && crate::hydrate_schedule::generation_is_current(generation.as_ref())
        {
            let _ = db.put_ci_log(&entry); // best-effort: the DB is a log cache; the drill still serves the fetched entry
        }
        entry
    };
    let DrillLogs {
        log_tail,
        log_summary,
        log_entries,
        cancelled,
    } = collect_drill_logs(&DrillLogParams {
        client: client.as_deref(),
        loc: &loc,
        run_id: &detail_id,
        jobs: &failing,
        cached: &cached,
        fresh: &fresh,
        deadline,
        cancel: &request.token.cancel,
        log_tail_lines: cfg.log_tail_lines,
        log_max_bytes: cfg.log_max_bytes,
    });
    if cancelled {
        return;
    }
    let payload = crate::detail::CiDetailPayload {
        run: detail,
        origin: wt.to_path_buf(),
        discarded_jobs,
        incomplete,
        detail_error,
        log_tail,
        log_summary,
        log_entries,
    };
    if let Some(result) = crate::hydrate_schedule::scheduled_delivery(
        generation.as_ref(),
        RefreshKind::CiDetail(Box::new(payload)),
    ) && tx.send(result).is_ok()
    {
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    }
}

/// Gather AI-account usage off the loop (each account's local credential home:
/// Codex rollup files offline, Claude/Antigravity via their on-disk OAuth token
/// plus a live fetch when `[usage] allow_network`) and deliver it via
/// `RefreshKind::Usage` — into the model, which feeds the statusbar badge and the
/// panel section, and into the overlay when it's open. `thegn_svc::usage::gather`
/// never errors: unreadable accounts come back `Unavailable`.
///
/// `interactive` distinguishes the user opening the overlay (which already
/// painted a loading shell and is waiting on this) from the periodic poll. It
/// only affects logging: both run on the blocking pool directly.
///
/// Deliberately NOT through [`crate::sched::spawn_bg`]. That lane *silently
/// skips* work when it is saturated, on the assumption that a periodic trigger
/// will retry shortly — which is true of the 2s model refresh and false here.
/// The lane is busiest during startup, which is exactly when the one-shot first
/// poll fires, so the badge stayed empty until the next tick a full
/// `poll_interval_secs` (300s by default) later. The thing the lane protects
/// against is a background refresh starving interactive hydration; one
/// network-bound task every five minutes, out of 32 blocking threads, is not
/// that.
/// Rolls up the last 7 days of model-proxy audit rows for the usage panel's
/// spend block. Runs off-loop (inside the usage `spawn_blocking`); a DB failure
/// yields `None` (no block), never an error on the loop.
fn proxy_spend_rollup() -> Option<thegn_core::proxy::stats::Rollup> {
    use thegn_core::store::ModelProxyStore;
    let db = thegn_core::db::Db::open().ok()?;
    let since_ms = chrono::Utc::now().timestamp_millis() - 7 * 86_400_000;
    let rows = db.model_proxy_requests_since(since_ms, 50_000).ok()?;
    if rows.is_empty() {
        return None;
    }
    Some(thegn_core::proxy::stats::rollup(&rows))
}

/// Project configured model-proxy cap breaches into the common notification
/// route. This runs only from an off-loop usage or proxy-budget worker.
fn notify_proxy_budget_breaches(budget: &thegn_core::config::BudgetConfig) {
    let db = match thegn_core::db::Db::open() {
        Ok(db) => db,
        Err(error) => {
            tracing::warn!(
                target: "thegn::usage",
                %error,
                "model-proxy budget alerts unavailable: database open failed"
            );
            return;
        }
    };
    notify_proxy_budget_breaches_in(&db, budget);
}

fn notify_proxy_budget_breaches_in(
    db: &thegn_core::db::Db,
    budget: &thegn_core::config::BudgetConfig,
) {
    use thegn_core::store::ModelProxyStore;

    let rows = match db.model_proxy_budget_states() {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(
                target: "thegn::usage",
                %error,
                "model-proxy budget alerts unavailable: state read failed"
            );
            return;
        }
    };
    let facts =
        thegn_core::budget_alert::classify_breaches(budget, &rows, thegn_core::util::now_ms());
    for fact in &facts {
        let alert = crate::usage_budget::notification(fact);
        if let Err(error) = crate::automation_events::emit_once(
            db,
            alert.kind,
            &alert.source_ref,
            &alert.message,
            &alert.worktree,
        ) {
            tracing::debug!(
                target: "thegn::usage",
                %error,
                scope = %fact.scope,
                dimension = fact.dimension.as_str(),
                "model-proxy budget notification cache write failed"
            );
        }
    }
}

pub(crate) fn spawn_usage(
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    cfg: thegn_core::config::UsageConfig,
    interactive: bool,
    proxy_enabled: bool,
    proxy_budget: thegn_core::config::BudgetConfig,
) {
    spawn_usage_with_generation(
        refresh_tx,
        waker,
        cfg,
        interactive,
        proxy_enabled,
        proxy_budget,
        None,
    );
}

pub(crate) fn spawn_usage_with_generation(
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    cfg: thegn_core::config::UsageConfig,
    interactive: bool,
    proxy_enabled: bool,
    proxy_budget: thegn_core::config::BudgetConfig,
    generation: Option<crate::hydrate_schedule::ScheduleFence>,
) {
    let tx = refresh_tx.clone();
    let cfg_for_rollup = cfg.clone();
    let waker_for_work = waker.clone();
    let generation_for_work = generation.clone();
    let work = move || {
        let waker = waker_for_work;
        let started = std::time::Instant::now();
        let accounts = thegn_svc::usage::gather(&cfg);
        // Errors surface, never swallow: `gather` degrades every failure to an
        // `Unavailable` row by contract, so without this a missing badge is a
        // mystery. `THEGN_LOG=thegn::usage=debug` explains it — the same lesson
        // the media watcher records in its module doc.
        if tracing::enabled!(target: "thegn::usage", tracing::Level::DEBUG) {
            for a in &accounts {
                tracing::debug!(
                    target: "thegn::usage",
                    provider = %a.provider,
                    account = %a.account_label,
                    state = ?a.state,
                    windows = a.windows.len(),
                    note = a.note.as_deref().unwrap_or(""),
                    home = ?a.home,
                    "usage account"
                );
            }
        }
        let ok = accounts
            .iter()
            .filter(|a| a.state == thegn_core::usage::UsageState::Ok)
            .count();
        tracing::debug!(
            target: "thegn::usage",
            accounts = accounts.len(),
            readable = ok,
            interactive,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "usage gather"
        );
        if !crate::hydrate_schedule::generation_is_current(generation_for_work.as_ref()) {
            return;
        }
        let history = record_usage_history(&cfg, &accounts, generation_for_work.as_ref());
        if proxy_enabled
            && proxy_budget.enabled
            && crate::hydrate_schedule::generation_is_current(generation_for_work.as_ref())
        {
            notify_proxy_budget_breaches(&proxy_budget);
        }
        // Proxy spend rolls up from the audit tables off-loop, on this same
        // cadence. Best-effort: a DB error just yields no block, never a stall.
        let proxy_spend = proxy_enabled.then(proxy_spend_rollup).flatten();
        let payload = crate::detail::UsagePayload {
            accounts,
            history,
            proxy_spend,
        };
        let result = RefreshKind::Usage(Box::new(payload));
        let result = generation_for_work
            .as_ref()
            .map_or(result.clone(), |(_, generation)| RefreshKind::Scheduled {
                generation: *generation,
                kind: Box::new(result),
            });
        if crate::hydrate_schedule::generation_is_current(generation_for_work.as_ref())
            && tx.send(result).is_ok()
        {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    };
    tokio::task::spawn_blocking(work);
    // The transcript rollup is a SEPARATE task on purpose. It reads up to two
    // thousand files, and running it before the send above meant the windows —
    // the whole point of the feature — waited on a scan that outlasted the
    // first minute, leaving the badge blank. Nothing the gauge shows depends on
    // it, so it must never be in front of it.
    spawn_usage_rollup(refresh_tx, waker, cfg_for_rollup, generation);
}

/// Check proxy budgets on the blocking pool when account usage tracking is
/// disabled. This path deliberately does not call the account gatherer.
pub(crate) fn spawn_proxy_budget_notifications(
    budget: thegn_core::config::BudgetConfig,
    generation: Option<crate::hydrate_schedule::ScheduleFence>,
) {
    tokio::task::spawn_blocking(move || {
        if crate::hydrate_schedule::generation_is_current(generation.as_ref()) {
            notify_proxy_budget_breaches(&budget);
        }
    });
}

/// Refresh the host-wide transcript token rollup after startup, at most once
/// per [`ROLLUP_INTERVAL`]. Delivered on its own `RefreshKind` so a slow scan
/// can never delay the per-account windows.
fn spawn_usage_rollup(
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    cfg: thegn_core::config::UsageConfig,
    generation: Option<crate::hydrate_schedule::ScheduleFence>,
) {
    if !cfg.token_rollups || !usage_rollup_due() {
        return;
    }
    let tx = refresh_tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        let mut reservation = UsageRollupReservation::new(usage_rollup_schedule());
        let started = std::time::Instant::now();
        let Some(r) = thegn_svc::usage::token_rollup(&cfg) else {
            return;
        };
        reservation.succeed();
        tracing::debug!(
            target: "thegn::usage",
            records = r.rollup.records,
            skipped = r.skipped,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "usage token rollup"
        );
        let view = crate::detail::TokenRollupView {
            rollup: r.rollup,
            skipped: r.skipped,
        };
        let result = RefreshKind::UsageTokens(Box::new(view));
        let result = generation
            .as_ref()
            .map_or(result.clone(), |(_, generation)| RefreshKind::Scheduled {
                generation: *generation,
                kind: Box::new(result),
            });
        if crate::hydrate_schedule::generation_is_current(generation.as_ref())
            && tx.send(result).is_ok()
        {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

/// Keep transcript scans out of the launch window. Far longer than the
/// startup path needs, and still short enough that an opt-in token overlay
/// gets its first totals promptly after the app has settled.
const ROLLUP_STARTUP_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

/// Minimum wall-clock gap between transcript rollup scans. Far longer than the
/// usage poll: the scan reads thousands of files, and token totals move slowly
/// enough that an hour-old number is not misleading.
const ROLLUP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

/// Whether this gather should also refresh the transcript rollup. True the first
/// time, then once per [`ROLLUP_INTERVAL`]. Process-global rather than per-call
/// so an interactive refresh and the ticker share one budget — otherwise
/// opening the overlay repeatedly would rescan every time.
fn usage_rollup_due() -> bool {
    use std::sync::OnceLock;
    static STARTED: OnceLock<std::time::Instant> = OnceLock::new();
    let Ok(mut schedule) = usage_rollup_schedule().lock() else {
        return false; // poisoned: skip the expensive work, never panic the task
    };
    let now = std::time::Instant::now();
    let started = *STARTED.get_or_init(|| now);
    usage_rollup_begin_at(&mut schedule, started, now)
}

#[derive(Default)]
struct UsageRollupSchedule {
    last: Option<std::time::Instant>,
    in_flight: bool,
}

fn usage_rollup_schedule() -> &'static std::sync::Mutex<UsageRollupSchedule> {
    static SCHEDULE: std::sync::OnceLock<std::sync::Mutex<UsageRollupSchedule>> =
        std::sync::OnceLock::new();
    SCHEDULE.get_or_init(|| std::sync::Mutex::new(UsageRollupSchedule::default()))
}

fn usage_rollup_begin_at(
    schedule: &mut UsageRollupSchedule,
    started: std::time::Instant,
    now: std::time::Instant,
) -> bool {
    if schedule.in_flight || !usage_rollup_due_at(started, schedule.last, now) {
        return false;
    }
    schedule.in_flight = true;
    true
}

fn usage_rollup_finish_at(
    schedule: &mut UsageRollupSchedule,
    now: std::time::Instant,
    succeeded: bool,
) {
    if succeeded {
        schedule.last = Some(now);
    }
    schedule.in_flight = false;
}

/// Record the interval only after the transcript scan returned a rollup.
struct UsageRollupReservation<'a> {
    schedule: &'a std::sync::Mutex<UsageRollupSchedule>,
    succeeded: bool,
}

impl<'a> UsageRollupReservation<'a> {
    fn new(schedule: &'a std::sync::Mutex<UsageRollupSchedule>) -> Self {
        Self {
            schedule,
            succeeded: false,
        }
    }

    fn succeed(&mut self) {
        self.succeeded = true;
    }
}

impl Drop for UsageRollupReservation<'_> {
    fn drop(&mut self) {
        if let Ok(mut schedule) = self.schedule.lock() {
            usage_rollup_finish_at(&mut schedule, std::time::Instant::now(), self.succeeded);
        }
    }
}

fn usage_rollup_due_at(
    started: std::time::Instant,
    last: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    now.duration_since(started) >= ROLLUP_STARTUP_DELAY
        && last.is_none_or(|t| now.duration_since(t) >= ROLLUP_INTERVAL)
}

/// Persist this gather's windows and read back the recent history for each.
///
/// Best-effort throughout: the DB is a cache here (the provider is the source of
/// truth), so a failed open or write costs a sparkline, never the gather. Runs
/// off-loop, inside the same background task as the gather itself.
fn record_usage_history(
    cfg: &thegn_core::config::UsageConfig,
    accounts: &[thegn_core::usage::AccountUsage],
    generation: Option<&crate::hydrate_schedule::ScheduleFence>,
) -> std::collections::BTreeMap<String, Vec<(i64, f32)>> {
    if cfg.history_days == 0 {
        return std::collections::BTreeMap::new();
    }
    let Ok(db) = thegn_core::db::Db::open() else {
        return std::collections::BTreeMap::new();
    };
    let now = thegn_core::util::now();
    let can_write = crate::hydrate_schedule::generation_is_current(generation);
    record_usage_history_in_store(&db, cfg, accounts, now, can_write)
}

fn record_usage_history_in_store(
    db: &dyn thegn_core::store::UsageStore,
    cfg: &thegn_core::config::UsageConfig,
    accounts: &[thegn_core::usage::AccountUsage],
    now: i64,
    can_write: bool,
) -> std::collections::BTreeMap<String, Vec<(i64, f32)>> {
    use thegn_core::store::UsageSample;
    let mut out = std::collections::BTreeMap::new();
    if cfg.history_days == 0 {
        return out;
    }
    let windows = usage_history_windows(accounts);
    let samples: Vec<UsageSample> = accounts
        .iter()
        // Only readable accounts are observations. Recording a zero for an
        // account we simply could not reach would draw a cliff in its trend and
        // then read as a "reset" to the forecast.
        .filter(|a| usage_account_can_record(a))
        .flat_map(|a| {
            a.windows.iter().map(move |w| UsageSample {
                account_key: a.key.clone(),
                window: w.label.clone(),
                used_percent: w.used_percent,
                resets_at: w.resets_at,
                sampled_at: now,
            })
        })
        .collect();
    let since = now.saturating_sub(i64::from(cfg.history_days) * 86_400);
    // Prune BEFORE inserting so the put's dedupe compares against the retained
    // window: an unchanged account whose only row has aged out must get a fresh
    // row this poll, not have the put skip it and the prune then delete it.
    if can_write {
        let _ = db.prune_usage_samples(since); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
        // best-effort: history is a nicety; a write failure must not fail the poll.
        let _ = db.put_usage_samples(&samples);
    }
    for (account_key, window) in windows {
        let hist = db
            .usage_history(&account_key, &window, since)
            .unwrap_or_default();
        out.insert(
            crate::detail::history_key(&account_key, &window),
            hist.into_iter()
                .map(|h| (h.sampled_at, h.used_percent))
                .collect(),
        );
    }
    out
}

fn usage_history_windows(accounts: &[thegn_core::usage::AccountUsage]) -> Vec<(String, String)> {
    accounts
        .iter()
        .filter(|account| account.state == thegn_core::usage::UsageState::Ok)
        .flat_map(|account| {
            account
                .windows
                .iter()
                .map(move |window| (account.key.clone(), window.label.clone()))
        })
        .collect()
}

fn usage_account_can_record(account: &thegn_core::usage::AccountUsage) -> bool {
    account.state == thegn_core::usage::UsageState::Ok
        && !(account.provider == "codex" && account.observed_at.is_none())
}

/// Run a full-screen PR-view action off the loop, posting an in-progress status
/// and pulsing a `RefreshKind::Pr` on completion (which re-hydrates the panel
/// cache and, if the view is open, re-fetches its diff + conversation). Mirrors
/// `run.rs`'s `spawn_pr_action`; `OpenUrl` is handled inline (no `gh`).
pub(crate) fn run_pr_view_action(
    session: &Session,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    model: &mut FrameModel,
    action: crate::pr_view::PrViewAction,
) {
    use crate::pr_view::PrViewAction as A;
    use thegn_core::forge::{ForgeError, LineComment, PrRef, RepoRef};

    if let A::OpenUrl(url) = &action {
        model.status = open_status(open_url_detached(url), || "Opened PR in the browser".into());
        return;
    }
    let (label, status): (&'static str, &'static str) = match &action {
        A::Merge { method, .. } => (
            "pr merge",
            match method {
                thegn_core::forge::model::MergeMethod::Squash => "Merging PR (squash)…",
                thegn_core::forge::model::MergeMethod::Merge => "Merging PR (merge)…",
                thegn_core::forge::model::MergeMethod::Rebase => "Merging PR (rebase)…",
            },
        ),
        A::Approve { .. } => ("pr approve", "Approving PR…"),
        A::Rerun => ("pr rerun-checks", "Re-running failed checks…"),
        A::Comment { .. } => ("pr comment", "Posting comment…"),
        A::Review { .. } => ("pr review", "Submitting review…"),
        A::Reply { .. } => ("pr reply", "Posting reply…"),
        A::LineComment { .. } => ("pr line-comment", "Posting line comment…"),
        A::Handoff(_) => ("pr review handoff", "Passing review feedback…"),
        A::OpenUrl(_) => unreachable!("handled above"),
    };
    model.status = status.into();
    let wt = active_tab_path(session);
    let tx = refresh_tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        let loc = match thegn_core::remote::GitLoc::for_worktree_op(&wt, label) {
            Ok(loc) => loc,
            Err(error) => {
                thegn_core::msg::warn(&error);
                if let Err(send_error) = tx.send(RefreshKind::PrActionStatus(error.clone())) {
                    tracing::debug!(%send_error, "PR action refusal status was not delivered");
                }
                if tx.send(RefreshKind::Pr).is_ok()
                    && let Err(wake_error) = waker.wake()
                {
                    tracing::debug!(%wake_error, "terminal wake after PR action refusal failed");
                }
                return;
            }
        };
        let forges = crate::forge_handle::get();
        let forge = forges.for_loc(&loc);
        let cur = PrRef::Current;
        let (res, action_status): (Result<(), ForgeError>, Option<String>) = match action {
            A::Merge {
                method,
                number,
                expected_head,
            } => {
                let outcome = crate::cmd::pr::merge_reviewed_head(
                    forge,
                    &loc,
                    &crate::cmd::pr::ReviewedPr {
                        number,
                        head: &expected_head,
                    },
                    method,
                    false,
                    false,
                );
                let outcome_text = crate::cmd::pr::merge_outcome_text(&outcome);
                let status = match &outcome_text {
                    Ok(text) | Err(text) => text.clone(),
                };
                if let Err(error) = tx.send(RefreshKind::PrActionStatus(status)) {
                    tracing::debug!(%error, "PR merge outcome status was not delivered");
                }
                (
                    match outcome_text {
                        Ok(text) => {
                            thegn_core::msg::info(&text);
                            Ok(())
                        }
                        Err(text) => Err(ForgeError::Other(text)),
                    },
                    None,
                )
            }
            A::Approve {
                number,
                expected_head,
            } => {
                let result = crate::cmd::pr::review_reviewed_head(
                    forge,
                    &loc,
                    &crate::cmd::pr::ReviewedPr {
                        number,
                        head: &expected_head,
                    },
                    thegn_core::forge::model::ReviewState::Approve,
                    None,
                );
                match result {
                    Ok(()) => (Ok(()), Some(format!("PR #{number} approved"))),
                    Err(error) => (Err(error), None),
                }
            }
            A::Rerun => match forge.rerun_failed(&loc, cur) {
                Ok(0) => (Ok(()), Some("no failed checks to re-run".into())),
                Ok(count) => (
                    Ok(()),
                    Some(format!("re-ran {count} failed workflow run(s)")),
                ),
                Err(error) => (Err(error), None),
            },
            A::Comment { body } => (forge.comment(&loc, cur, &body), None),
            A::Review {
                state,
                body,
                number,
                expected_head,
            } => {
                let result = crate::cmd::pr::review_reviewed_head(
                    forge,
                    &loc,
                    &crate::cmd::pr::ReviewedPr {
                        number,
                        head: &expected_head,
                    },
                    state,
                    Some(&body),
                );
                match result {
                    Ok(()) => (Ok(()), Some(format!("review submitted on PR #{number}"))),
                    Err(error) => (Err(error), None),
                }
            }
            A::Reply { thread_id, body } => (forge.reply_thread(&loc, &thread_id, &body), None),
            A::LineComment {
                owner,
                repo,
                number,
                commit_id,
                path,
                line,
                body,
            } => (
                forge.add_line_comment(
                    &loc,
                    LineComment {
                        repo: &RepoRef { owner, repo },
                        number,
                        commit_id: &commit_id,
                        path: &path,
                        line,
                        body: &body,
                    },
                ),
                None,
            ),
            A::Handoff(_) => (Ok(()), None),
            A::OpenUrl(_) => (Ok(()), None),
        };
        let status = match res {
            Ok(()) => action_status,
            Err(error) => {
                let status = format!("{label} failed: {}", error.describe());
                thegn_core::msg::warn(&status);
                matches!(label, "pr approve" | "pr review" | "pr rerun-checks").then_some(status)
            }
        };
        if let Some(status) = status
            && let Err(error) = tx.send(RefreshKind::PrActionStatus(status))
        {
            tracing::debug!(%error, "PR action status was not delivered");
        }
        if tx.send(RefreshKind::Pr).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

pub(crate) struct PanelPrActionCtx<'a> {
    pub(crate) model: &'a mut FrameModel,
    pub(crate) session: &'a Session,
    pub(crate) refresh_tx: &'a UnboundedSender<RefreshKind>,
    pub(crate) waker: &'a TerminalWaker,
    pub(crate) active_menu: &'a mut Option<crate::menu::MenuOverlay>,
    pub(crate) pr_view: &'a mut Option<PrView>,
    pub(crate) pr_view_gen: &'a mut u64,
    pub(crate) pr_view_tx: &'a UnboundedSender<PrViewData>,
}

/// Blockers known from the cached panel snapshot. Empty means no known blocker.
pub(crate) fn pr_merge_blockers(panel: &crate::panel::PanelData) -> Vec<String> {
    use crate::panel::CheckState;
    let mut blockers = Vec::new();
    let failed: Vec<&str> = panel
        .checks
        .iter()
        .filter(|check| check.state == CheckState::Fail)
        .map(|check| check.name.as_str())
        .collect();
    if !failed.is_empty() {
        blockers.push(format!("{} failing check(s): {}", failed.len(), failed[0]));
    }
    let pending = panel
        .checks
        .iter()
        .filter(|check| check.state == CheckState::Pending)
        .count();
    if pending > 0 {
        blockers.push(format!("{pending} pending check(s)"));
    }
    if panel
        .pr
        .as_ref()
        .and_then(|pr| pr.review_decision.as_deref())
        == Some("CHANGES_REQUESTED")
    {
        blockers.push("changes requested".into());
    }
    let unresolved = panel
        .threads
        .iter()
        .filter(|thread| !thread.resolved)
        .count();
    if unresolved > 0 {
        blockers.push(format!("{unresolved} unresolved review thread(s)"));
    }
    if panel.pr.as_ref().is_some_and(|pr| pr.is_draft) {
        blockers.push("draft PR".into());
    }
    if panel.pr_mergeable == "CONFLICTING" {
        blockers.push("conflicting merge".into());
    }
    if matches!(
        panel.pr_merge_state.as_str(),
        "BLOCKED" | "DIRTY" | "BEHIND"
    ) {
        blockers.push(format!(
            "merge state {}",
            panel.pr_merge_state.to_lowercase()
        ));
    }
    blockers
}

pub(crate) fn pr_merge_method(arg: &str) -> Option<thegn_core::forge::model::MergeMethod> {
    use thegn_core::forge::model::MergeMethod;
    match arg {
        "squash" => Some(MergeMethod::Squash),
        "merge" => Some(MergeMethod::Merge),
        "rebase" => Some(MergeMethod::Rebase),
        _ => None,
    }
}

fn pr_rerun_refusal(panel: &crate::panel::PanelData) -> Option<&'static str> {
    panel
        .pr
        .is_none()
        .then_some("No pull request: nothing to re-run")
}

pub(crate) fn run_pr_merge(
    session: &Session,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    model: &mut FrameModel,
    method: thegn_core::forge::model::MergeMethod,
) {
    match pr_merge_request(&model.panel, method) {
        Ok(action) => run_pr_view_action(session, refresh_tx, waker, model, action),
        Err(reason) => model.status = reason.into(),
    }
}

pub(crate) fn pr_merge_request(
    panel: &crate::panel::PanelData,
    method: thegn_core::forge::model::MergeMethod,
) -> std::result::Result<crate::pr_view::PrViewAction, &'static str> {
    let Some(pr) = panel.pr.as_ref() else {
        return Err("PR head unknown; refresh the panel before merging");
    };
    if pr.number == 0 || panel.pr_head_oid.is_empty() {
        return Err("PR head unknown; refresh the panel before merging");
    }
    Ok(crate::pr_view::PrViewAction::Merge {
        method,
        number: pr.number,
        expected_head: panel.pr_head_oid.clone(),
    })
}

pub(crate) fn pr_review_target(
    panel: &crate::panel::PanelData,
) -> std::result::Result<(u64, String), &'static str> {
    let Some(pr) = panel.pr.as_ref() else {
        return Err("PR head unknown; refresh the panel before approving");
    };
    if pr.number == 0 || panel.pr_head_oid.is_empty() {
        return Err("PR head unknown; refresh the panel before approving");
    }
    Ok((pr.number, panel.pr_head_oid.clone()))
}

pub(crate) fn run_pr_create(
    session: &Session,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    model: &mut FrameModel,
) {
    model.status = "Creating PR from branch commits…".into();
    let wt = active_tab_path(session);
    let tx = refresh_tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        let loc = match thegn_core::remote::GitLoc::for_worktree_op(&wt, "pr create") {
            Ok(loc) => loc,
            Err(error) => {
                thegn_core::msg::warn(&error);
                return;
            }
        };
        let opts = thegn_core::forge::model::CreateOpts {
            title: None,
            body: None,
            base: None,
            draft: false,
            web: false,
            fill: true,
        };
        let forges = crate::forge_handle::get();
        if let Err(e) = forges.for_loc(&loc).create_pr(&loc, &opts) {
            thegn_core::msg::warn(&format!("pr create failed: {}", e.describe()));
        }
        if tx.send(RefreshKind::Pr).is_ok()
            && let Err(error) = waker.wake()
        {
            tracing::debug!(target: "thegn::pr", %error, "terminal wake after PR creation failed");
        }
    });
}

pub(crate) fn handle_pr_menu_pick(
    choice: &crate::menu::MenuChoice,
    session: &Session,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    model: &mut FrameModel,
) -> bool {
    match choice {
        crate::menu::MenuChoice::Confirm {
            tag: "pr-merge",
            arg,
        } => {
            if let Some(method) = pr_merge_method(arg) {
                run_pr_merge(session, refresh_tx, waker, model, method);
            }
            true
        }
        crate::menu::MenuChoice::Confirm {
            tag: "pr-create", ..
        } => {
            run_pr_create(session, refresh_tx, waker, model);
            true
        }
        _ => false,
    }
}

/// Route panel PR action keys. Returns whether the key was claimed.
pub(crate) fn panel_pr_action_key(key: char, ctx: &mut PanelPrActionCtx<'_>) -> bool {
    use crate::pr_view::PrViewAction as A;
    let has_pr = ctx.model.panel.pr.is_some();
    match key {
        'M' if has_pr => {
            let number = ctx.model.panel.pr.as_ref().map_or(0, |pr| pr.number);
            let blockers = pr_merge_blockers(&ctx.model.panel);
            *ctx.active_menu = Some(crate::menu::pr_merge_menu(number, &blockers));
            ctx.model.status = "confirm PR merge".into();
        }
        'M' => ctx.model.status = "No pull request to merge".into(),
        'A' if has_pr => match pr_review_target(&ctx.model.panel) {
            Ok((number, expected_head)) => run_pr_view_action(
                ctx.session,
                ctx.refresh_tx,
                ctx.waker,
                ctx.model,
                A::Approve {
                    number,
                    expected_head,
                },
            ),
            Err(reason) => ctx.model.status = reason.into(),
        },
        'A' => ctx.model.status = "No pull request to approve".into(),
        'r' => {
            if let Some(status) = pr_rerun_refusal(&ctx.model.panel) {
                ctx.model.status = status.into();
            } else {
                run_pr_view_action(ctx.session, ctx.refresh_tx, ctx.waker, ctx.model, A::Rerun);
            }
        }
        'o' if has_pr => {
            let url = ctx
                .model
                .panel
                .pr
                .as_ref()
                .map(|p| p.url.clone())
                .unwrap_or_default();
            run_pr_view_action(
                ctx.session,
                ctx.refresh_tx,
                ctx.waker,
                ctx.model,
                A::OpenUrl(url),
            );
        }
        'o' => ctx.model.status = "No pull request to open".into(),
        'c' if has_pr => {
            if let Some(mut view) = open_pr_view(
                ctx.model,
                ctx.session,
                ctx.pr_view_gen,
                ctx.pr_view_tx,
                ctx.waker,
                ctx.refresh_tx,
            ) {
                view.start_comment();
                *ctx.pr_view = Some(view);
            }
        }
        'c' => {
            let branch = ctx.model.panel.branch.clone();
            *ctx.active_menu = Some(crate::menu::confirm_menu(
                "create pull request?",
                format!(
                    "push {branch} and open a PR titled from its commits (gh pr create --fill)?"
                ),
                "pr-create",
                String::new(),
                false,
            ));
            ctx.model.status = "confirm PR create".into();
        }
        _ => return false,
    }
    true
}

/// Fetch the full-screen PR view's async data (conversation + diff) off the
/// loop and deliver it over `tx`. Single-flight via `generation` — the loop
/// drops deliveries from a stale generation. Best-effort: a failed fetch leaves
/// that half `None` (the view shows "loading" / degrades) and logs the reason.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_pr_view_fetch(
    session: Session,
    owner: String,
    repo: String,
    number: u64,
    target: thegn_core::forge::PrRef,
    branch: String,
    head_oid: String,
    generation: u64,
    tx: &UnboundedSender<PrViewData>,
    waker: &TerminalWaker,
    refresh_tx: &UnboundedSender<RefreshKind>,
    schedule_fence: Option<crate::hydrate_schedule::ScheduleFence>,
) {
    let tx = tx.clone();
    let waker = waker.clone();
    let refresh_tx = refresh_tx.clone();
    tokio::task::spawn_blocking(move || {
        let wt = active_tab_path(&session);
        let loc = thegn_core::remote::GitLoc::for_worktree(&wt);
        let cache_key = thegn_core::remote::GitLoc::worktree_cache_key(&wt);
        let cached = (target == thegn_core::forge::PrRef::Current)
            .then(|| {
                thegn_core::db::Db::open()
                    .ok()
                    .and_then(|db| db.get_pr_review_cache(&cache_key).ok().flatten())
                    .filter(|snapshot| {
                        snapshot.branch == branch
                            && snapshot.pr_number == number
                            && snapshot.head_oid == head_oid
                    })
            })
            .flatten();
        let forges = crate::forge_handle::get();
        let forge = forges.for_loc(&loc);
        let repo_ref = thegn_core::forge::RepoRef { owner, repo };
        let conversation = match forge.conversation(&loc, &repo_ref, number) {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(target: "thegn::panel", error = %e, "PR conversation fetch failed; the view opens without it");
                None
            }
        };
        let diff = match forge.pr_diff(&loc, target) {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::warn!(target: "thegn::panel", error = %e, "PR diff fetch failed; the view opens without it");
                None
            }
        };
        let live_complete = conversation.is_some() && diff.is_some();
        let review = if target == thegn_core::forge::PrRef::Current {
            match (conversation.clone(), diff.clone()) {
                (Some(conversation), Some(diff)) => {
                    let snapshot = thegn_core::review::PrReviewSnapshot {
                        worktree_key: cache_key,
                        branch,
                        pr_number: number,
                        head_oid,
                        fetched_at: thegn_core::util::now(),
                        conversation,
                        diff,
                    };
                    // Branch/head are filled by the panel identity in the loop;
                    // an incomplete identity is intentionally not cached or
                    // presented as a current snapshot.
                    Some(snapshot)
                }
                _ => cached.clone(),
            }
        } else {
            None
        };
        let data = PrViewData {
            generation,
            conversation: review
                .as_ref()
                .map(|r| r.conversation.clone())
                .or(conversation),
            diff: review.as_ref().map(|r| r.diff.clone()).or(diff),
            review,
            review_status: if live_complete {
                None
            } else if cached.is_some() {
                Some("showing cached PR review".into())
            } else {
                Some("PR review unavailable or unsupported".into())
            },
        };
        // A complete remote result is delivered to the modal. The identity
        // fields are stamped by the caller's current PR facts before the
        // cache write, so a transient/partial fetch leaves the old row intact.
        if target == thegn_core::forge::PrRef::Current
            && live_complete
            && let Some(snapshot) = data
                .review
                .clone()
                .filter(|s| !s.branch.is_empty() && !s.head_oid.is_empty())
            && let Ok(db) = thegn_core::db::Db::open()
            && crate::hydrate_schedule::generation_is_current(schedule_fence.as_ref())
        {
            let _ = db.put_pr_review_cache(&snapshot);
            if let Some(result) = crate::hydrate_schedule::scheduled_delivery(
                schedule_fence.as_ref(),
                RefreshKind::Model,
            ) && refresh_tx.send(result).is_ok()
            {
                let _ = waker.wake();
            }
        }
        // `data` is the PR view payload on its own channel, not a
        // `RefreshKind`, so it is fenced by the generation check directly —
        // `scheduled_delivery` only wraps refresh kinds. A stale scheduled
        // fetch is dropped here rather than rendered; an untagged (manual or
        // event-driven) fetch has no fence and always delivers.
        if crate::hydrate_schedule::generation_is_current(schedule_fence.as_ref())
            && tx.send(data).is_ok()
        {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

/// Open the full-screen PR view from the panel's cached PR data, kicking its
/// async diff + conversation fetch. `None` (with a status set by the caller)
/// when there's no PR.
pub(crate) fn open_pr_view(
    model: &FrameModel,
    session: &Session,
    gen_ctr: &mut u64,
    tx: &UnboundedSender<PrViewData>,
    waker: &TerminalWaker,
    refresh_tx: &UnboundedSender<RefreshKind>,
) -> Option<PrView> {
    let pr = model.panel.pr.as_ref()?;
    *gen_ctr += 1;
    let mut v = PrView::open(
        pr,
        &model.panel.checks,
        &model.panel.pr_base,
        &model.panel.pr_head_oid,
        &model.panel.pr_mergeable,
        &model.panel.pr_merge_state,
    );
    v.branch = model.panel.branch.clone();
    v.generation = *gen_ctr;
    if !v.owner.is_empty() {
        spawn_pr_view_fetch(
            session.clone(),
            v.owner.clone(),
            v.repo.clone(),
            v.number,
            v.target,
            v.branch.clone(),
            v.head_sha.clone(),
            *gen_ctr,
            tx,
            waker,
            refresh_tx,
            None,
        );
    }
    Some(v)
}

pub(crate) struct PrViewOpenCtx<'a> {
    pub session: &'a Session,
    pub gen_ctr: &'a mut u64,
    pub tx: &'a UnboundedSender<PrViewData>,
    pub waker: &'a TerminalWaker,
    pub refresh_tx: &'a UnboundedSender<RefreshKind>,
}

pub(crate) fn open_pr_view_number(
    owner: String,
    repo: String,
    number: u64,
    url: String,
    wiring: PrViewOpenCtx<'_>,
) -> PrView {
    *wiring.gen_ctr += 1;
    let mut view = PrView::for_number(owner, repo, number, url);
    view.generation = *wiring.gen_ctr;
    spawn_pr_view_fetch(
        wiring.session.clone(),
        view.owner.clone(),
        view.repo.clone(),
        view.number,
        view.target,
        view.branch.clone(),
        view.head_sha.clone(),
        *wiring.gen_ctr,
        wiring.tx,
        wiring.waker,
        wiring.refresh_tx,
        None,
    );
    view
}

/// Re-kick the open view's fetch (after a write) so new comments/reviews show.
pub(crate) fn refetch_pr_view(
    view: Option<&mut PrView>,
    session: &Session,
    gen_ctr: &mut u64,
    tx: &UnboundedSender<PrViewData>,
    waker: &TerminalWaker,
    refresh_tx: &UnboundedSender<RefreshKind>,
    schedule_fence: Option<crate::hydrate_schedule::ScheduleFence>,
) {
    if let Some(v) = view
        && !v.owner.is_empty()
    {
        *gen_ctr += 1;
        v.generation = *gen_ctr;
        spawn_pr_view_fetch(
            session.clone(),
            v.owner.clone(),
            v.repo.clone(),
            v.number,
            v.target,
            v.branch.clone(),
            v.head_sha.clone(),
            *gen_ctr,
            tx,
            waker,
            refresh_tx,
            schedule_fence,
        );
    }
}

/// Route a key to the open PR view: close it, do nothing, or run its action.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_pr_view_key(
    view: &mut Option<PrView>,
    key: &KeyCode,
    mods: Modifiers,
    session: &mut Session,
    panes: &mut crate::panes::Panes,
    focus: &mut crate::focus::FocusState,
    cfg: &thegn_core::config::Config,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    model: &mut FrameModel,
    active_menu: &mut Option<crate::menu::MenuOverlay>,
    ide_tx: &UnboundedSender<crate::ide_handoff::Outcome>,
) {
    let Some(v) = view.as_mut() else { return };
    match v.handle_key(key, mods) {
        PrViewOutcome::Close => *view = None,
        PrViewOutcome::Pending => {}
        PrViewOutcome::ConfirmMerge => {
            if let Some(message) = crate::pr_view::pr_view_write_refusal(v) {
                model.status = message.into();
            } else {
                let blockers = pr_merge_blockers(&model.panel);
                *active_menu = Some(crate::menu::pr_merge_menu(v.number, &blockers));
                model.status = "confirm PR merge".into();
            }
        }
        PrViewOutcome::Act(crate::pr_view::PrViewAction::Handoff(selection)) => {
            if let Some(message) = crate::pr_view::pr_view_write_refusal(v) {
                model.status = message.into();
                return;
            }
            if v.review.is_none() {
                v.status = Some("review feedback is still loading".into());
                return;
            }
            if matches!(
                crate::review_handoff::target(session, panes, cfg),
                crate::review_handoff::PaneTarget::Headless { .. }
            ) {
                v.pending_handoff = Some(selection);
                *active_menu = Some(headless_handoff_confirm_menu());
                model.status = "confirm headless review handoff".into();
            } else {
                dispatch_pr_handoff(
                    view, session, panes, focus, cfg, model, refresh_tx, waker, selection,
                );
            }
        }
        PrViewOutcome::Act(action) => {
            if let Some(message) = crate::pr_view::pr_view_action_refusal(v, &action) {
                model.status = message.into();
            } else {
                run_pr_view_action(session, refresh_tx, waker, model, action);
            }
        }
        PrViewOutcome::OpenInIde { path, line, note } => {
            dispatch_ide_location(
                session,
                cfg,
                model,
                ide_tx,
                waker,
                path,
                line,
                note,
                "PR review",
            );
        }
    }
}

fn headless_handoff_confirm_menu() -> crate::menu::MenuOverlay {
    crate::menu::confirm_menu(
        "send review to headless agent?",
        "Remote review text will be sent to the configured agent.",
        "pr-review-handoff",
        String::new(),
        true,
    )
}

/// Dispatch a handoff that has already passed any required confirmation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_pr_handoff(
    view: &mut Option<PrView>,
    session: &mut Session,
    panes: &mut crate::panes::Panes,
    focus: &mut crate::focus::FocusState,
    cfg: &thegn_core::config::Config,
    model: &mut FrameModel,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    selection: crate::review_handoff::ReviewSelection,
) {
    let Some(v) = view.as_mut() else { return };
    if let Some(snapshot) = v.review.clone() {
        crate::review_handoff::dispatch(
            session, panes, focus, cfg, model, refresh_tx, waker, snapshot, selection, &v.title,
            &v.url, &v.base,
        );
    } else {
        v.status = Some("review feedback is still loading".into());
    }
}

/// Apply an async delivery to the open view if its generation is current.
pub(crate) fn apply_pr_view_delivery(view: Option<&mut PrView>, data: PrViewData) -> bool {
    if let Some(v) = view
        && data.generation == v.generation
    {
        v.apply_data(data);
        return true;
    }
    false
}

/// Fetch the worktree's branch-point diff (the `thegn diff` range, incl.
/// uncommitted work), or compare it with an explicitly selected branch tip,
/// off the loop and deliver it over `tx`. Single-flight via `generation`; a
/// failed read delivers an unavailable notice rather than guessing at a range.
pub(crate) fn spawn_diff_view_fetch(
    session: Session,
    generation: u64,
    tx: &UnboundedSender<DiffViewData>,
    waker: &TerminalWaker,
    structural: Option<(String, crate::structural_diff::CaptureOpts)>,
    compare_tip: Option<String>,
    structural_request: Option<(
        thegn_core::config::Config,
        thegn_core::config::StructuralDiff,
        crate::structural_diff::CaptureOpts,
    )>,
) {
    let tx = tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        let wt = active_tab_path(&session);
        let loc = thegn_core::remote::GitLoc::for_worktree(&wt);
        let send_unavailable = |reason: String| {
            let data = DiffViewData {
                generation,
                diff: None,
                structural: Some(Err(format!("unavailable: {reason}"))),
                review: None,
                review_status: None,
            };
            if tx.send(data).is_ok() {
                let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            }
        };
        let target = match compare_tip {
            Some(tip) => Ok(tip),
            None => crate::cmd::diff::default_branch_checked(&loc).and_then(|base| {
                crate::cmd::diff::resolve_target(&loc, &base).map_err(|error| error.to_string())
            }),
        };
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                send_unavailable(error);
                return;
            }
        };
        let structural = structural.or_else(|| {
            structural_request.and_then(|(cfg, mode, opts)| {
                crate::structural_diff::choose(&cfg, mode).map(|difft| (difft, opts))
            })
        });
        let raw = match crate::cmd::diff::fetch_worktree_comparison(&loc, &target) {
            Ok(raw) => raw,
            Err(error) => {
                send_unavailable(format!("git diff failed: {error}"));
                return;
            }
        };
        let diff = thegn_core::forge::model::parse_unified_diff(&raw);
        // Structural render (best-effort): a failure becomes a fallback notice.
        let structural = structural.map(|(difft, opts)| {
            crate::structural_diff::capture(&loc, &target, None, &difft, &opts)
                .map_err(|e| format!("difft unavailable — showing internal diff ({e})"))
        });
        let data = DiffViewData {
            generation,
            diff: Some(diff),
            structural,
            review: None,
            review_status: None,
        };
        if tx.send(data).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

/// Open the in-app diff viewer for the active worktree, kicking its async load.
/// Honors `[git] structural_diff`: when structural and difft resolves, the view
/// requests a structural render (delivered alongside the internal diff).
pub(crate) fn open_diff_view(
    cfg: &thegn_core::config::Config,
    model: &FrameModel,
    session: &Session,
    gen_ctr: &mut u64,
    tx: &UnboundedSender<DiffViewData>,
    waker: &TerminalWaker,
) -> DiffView {
    *gen_ctr += 1;
    let wt = active_tab_path(session);
    let title = wt
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| format!("{n} · diff"))
        .unwrap_or_else(|| "diff".to_string());
    // Keyed by the session's repository root (pure), never the worktree
    // directory's basename: a linked worktree dir named like another repo
    // must not select that repo's `[workspace.*.git]` (THE-515).
    let mode = session.repo_root().map_or(cfg.git.structural_diff, |root| {
        cfg.repo_git(root).structural_diff
    });
    let structural = crate::structural_diff::choose(cfg, mode).map(|difft| {
        let light_bg = thegn_core::theme::relative_luminance(&cfg.palette().bg0) > 0.5;
        let opts = crate::structural_diff::CaptureOpts {
            light_bg,
            ..crate::structural_diff::CaptureOpts::default()
        };
        (difft, opts)
    });
    let want_structural = structural.is_some();
    spawn_diff_view_fetch(session.clone(), *gen_ctr, tx, waker, structural, None, None);
    let mut view = DiffView::with_structural(title, *gen_ctr, want_structural);
    let review = model
        .panel
        .review_snapshot
        .clone()
        .filter(|snapshot| review_snapshot_matches_panel(&model.panel, snapshot));
    view.set_review(review, model.panel.review_snapshot_status.clone());
    view
}

/// Open the read-only diff viewer against an exact ref selected in Branches.
pub(crate) fn open_diff_view_against_ref(
    cfg: &thegn_core::config::Config,
    branch: String,
    tip: String,
    session: &Session,
    gen_ctr: &mut u64,
    tx: &UnboundedSender<DiffViewData>,
    waker: &TerminalWaker,
) -> DiffView {
    *gen_ctr += 1;
    let title = format!("working tree · {branch}");
    let mode = session.repo_root().map_or(cfg.git.structural_diff, |root| {
        cfg.repo_git(root).structural_diff
    });
    let light_bg = thegn_core::theme::relative_luminance(&cfg.palette().bg0) > 0.5;
    let opts = crate::structural_diff::CaptureOpts {
        light_bg,
        ..crate::structural_diff::CaptureOpts::default()
    };
    spawn_diff_view_fetch(
        session.clone(),
        *gen_ctr,
        tx,
        waker,
        None,
        Some(tip),
        Some((cfg.clone(), mode, opts)),
    );
    DiffView::with_structural(
        title,
        *gen_ctr,
        mode != thegn_core::config::StructuralDiff::Off,
    )
}

/// Check that a cached deep review belongs to the panel's current PR identity.
/// The worktree's checked-out branch is the canonical cache branch identity;
/// the PR's remote head ref is provider metadata and may differ for forks.
pub(crate) fn review_snapshot_matches_panel(
    panel: &crate::panel::PanelData,
    snapshot: &thegn_core::review::PrReviewSnapshot,
) -> bool {
    panel.pr.as_ref().is_some_and(|pr| {
        snapshot.branch == panel.branch
            && snapshot.pr_number == pr.number
            && snapshot.head_oid == panel.pr_head_oid
    })
}

/// Route a key to the open diff viewer: close it, or consume it (read-only).
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_diff_view_key(
    view: &mut Option<DiffView>,
    key: &KeyCode,
    mods: Modifiers,
    session: &Session,
    cfg: &thegn_core::config::Config,
    model: &mut FrameModel,
    ide_tx: &UnboundedSender<crate::ide_handoff::Outcome>,
    waker: &TerminalWaker,
) {
    let Some(v) = view.as_mut() else { return };
    match v.handle_key(key, mods) {
        DiffViewOutcome::Close => *view = None,
        DiffViewOutcome::Pending => {}
        DiffViewOutcome::Status(status) => model.status = status,
        DiffViewOutcome::OpenInIde { path, line, note } => dispatch_ide_location(
            session,
            cfg,
            model,
            ide_tx,
            waker,
            path,
            line,
            note,
            "diff view",
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_ide_location(
    session: &Session,
    cfg: &thegn_core::config::Config,
    model: &mut FrameModel,
    ide_tx: &UnboundedSender<crate::ide_handoff::Outcome>,
    waker: &TerminalWaker,
    path: Option<String>,
    line: Option<usize>,
    note: Option<String>,
    source: &'static str,
) {
    match crate::ide_handoff::active_target(session, path.as_deref(), line, None) {
        Ok((target, workspace_slug)) => {
            crate::ide_handoff::dispatch(
                target,
                workspace_slug,
                source,
                crate::ide_handoff::PanePlacement::Tab,
                cfg,
                ide_tx,
                waker,
            );
            model.status = note.unwrap_or_else(|| "Opening selection in IDE…".into());
        }
        Err(error) => model.status = error,
    }
}

/// Apply an async delivery to the open viewer if its generation is current.
pub(crate) fn apply_diff_view_delivery(view: Option<&mut DiffView>, data: DiffViewData) -> bool {
    if let Some(v) = view
        && data.generation == v.generation
    {
        v.apply_data(data);
        return true;
    }
    false
}

/// Pager argv for the raw log. Build structured argv so the path remains one
/// literal argument regardless of the host shell's quoting rules.
fn log_pager_argv(pager: Option<&str>, path: &std::path::Path) -> Vec<String> {
    let mut argv: Vec<String> = pager
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("less")
        .split_ascii_whitespace()
        .map(str::to_owned)
        .collect();
    argv.push("+G".to_owned());
    argv.push(path.to_string_lossy().into_owned());
    argv
}

/// A transient status line for a CI mutation about to be spawned.
fn status_for(action: &DetailAction) -> &'static str {
    match action {
        DetailAction::CiTrigger { .. } => "Triggering selected CI workflow…",
        DetailAction::CiRerun { failed: true, .. } => "Re-running failed CI jobs…",
        DetailAction::CiRerun { .. } => "Re-running CI…",
        DetailAction::CiCancel { .. } => "Cancelling CI run…",
        _ => "",
    }
}

/// The mutable slice of event-loop state a CI action touches. Built inline at
/// each call site (Act dispatch, panel Select, panel action keys) so the loop
/// itself carries no CI logic.
pub(crate) struct CiActionCtx<'a> {
    pub session: &'a mut Session,
    pub panes: &'a mut Panes,
    pub model: &'a mut FrameModel,
    pub focus: &'a mut FocusState,
    pub sb: &'a mut SidebarState,
    pub need_relayout: &'a mut bool,
    pub center: Rect,
    pub cfg: &'a thegn_core::config::Config,
    pub refresh_tx: &'a UnboundedSender<RefreshKind>,
    pub waker: &'a TerminalWaker,
}

impl CiActionCtx<'_> {
    /// The run id at the panel's row cursor (if any). Resolves through the
    /// section's `display_runs` (one row per workflow), NOT raw `ci_runs`, so
    /// the action hits exactly the run the user sees on the cursor row.
    fn run_id_at(&self, cursor: usize) -> Option<String> {
        crate::panel::sections::ci::display_runs(&self.model.panel)
            .get(cursor)
            .map(|r| r.id.clone())
    }

    /// Kick the off-loop fetch that fills a CI-run drill (the overlay already
    /// swapped to the run's header in place). The result lands back in the modal
    /// via `RefreshKind::CiDetail` — no pane is spawned (that one-shot pane was
    /// the "crashed quickly" bug: it printed and exited instantly).
    fn drill_ci_detail(
        &mut self,
        run: thegn_core::ci::CiRun,
        overlay: Option<&mut crate::detail::DetailOverlay>,
    ) {
        self.model.status = "Fetching CI run detail\u{2026}".into();
        let wt = active_tab_path(self.session);
        if let Some(ov) = overlay {
            ov.bind_ci_origin(&run.id, &wt);
        }
        spawn_ci_detail(wt, &self.cfg.ci, self.refresh_tx, self.waker, run, None);
    }

    /// Force a CI run-history refetch (the `g` key): bypasses the `[ci]
    /// ttl_secs` guard so the user never stares at data they just asked to
    /// update. The fetch runs off-loop via the normal refresh path.
    fn refresh_ci(&mut self) {
        self.model.status = "Refreshing CI runs\u{2026}".into();
        if self
            .refresh_tx
            .send(RefreshKind::Ci { force: true })
            .is_ok()
        {
            let _ = self.waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    }

    /// Fetch one month's calendar events off the loop.
    ///
    /// The popup has already painted the month; only the day markers and the
    /// agenda are waiting on this, so nothing here is on a latency path and it
    /// deliberately posts no status message.
    fn spawn_calendar_fetch(
        &mut self,
        year: i32,
        month: u32,
        from: chrono::NaiveDate,
        to: chrono::NaiveDate,
    ) {
        crate::sched::report_required_result(crate::hydrate_calendar::spawn_month_fetch(
            self.cfg.calendar.clone(),
            year,
            month,
            from,
            to,
            self.refresh_tx.clone(),
            self.waker.clone(),
        ));
    }

    /// Fire a CI mutation off the loop after posting an in-progress status.
    fn spawn_mutation(&mut self, action: DetailAction) {
        self.model.status = status_for(&action).into();
        spawn_ci_action(
            self.session,
            &self.cfg.ci,
            self.refresh_tx,
            self.waker,
            action,
        );
    }

    /// Re-read and authorize a cached CI-failure candidate off the compositor
    /// thread.  The coordinator performs the provider/head/queue checks and
    /// claims the candidate immediately before the existing agent spawn.
    fn spawn_autofix(&mut self, candidate: thegn_core::ci_log::CiLogCandidate) {
        self.model.status = "Authorizing CI autofix…".into();
        let full = self.cfg.clone();
        let tx = self.refresh_tx.clone();
        let waker = self.waker.clone();
        tokio::task::spawn_blocking(move || {
            let result = match thegn_core::db::Db::open() {
                Ok(db) => crate::ci_refresh::ci_autofix::authorize(&full, &db, &candidate),
                Err(error) => Err(format!("Could not open the state database: {error}")),
            };
            if let Some(status) = crate::ci_refresh::ci_autofix::authorization_status(result)
                && tx
                    .send(crate::hydrate::RefreshKind::PrActionStatus(status))
                    .is_ok()
            {
                let _ = waker.wake();
            }
            if tx.send(RefreshKind::Model).is_ok() {
                let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            }
        });
    }

    /// Execute a detail-overlay row action, returning the overlay to *retain*
    /// (the CI drill keeps it open to fill in place) or `None` to close it — the
    /// loop assigns the result back to its `bar_detail` slot. Covers the CI badge
    /// (`OpenUrl`/`DrillCiRun`/rerun/cancel) and the notifications badge (worktree
    /// focus, inbox management, log pager, copy).
    pub(crate) fn run_detail_action(
        &mut self,
        action: DetailAction,
        mut overlay: Option<crate::detail::DetailOverlay>,
    ) -> Option<crate::detail::DetailOverlay> {
        let keep = action.keeps_overlay();
        match action {
            DetailAction::OpenUrl(u) => {
                self.model.status = open_status(open_url_detached(&u), || {
                    "Opened CI run in the browser".into()
                });
            }
            // Intercepted by the loop's Act arm, which owns the monitor slot
            // and the saved prefs this needs. Unreachable here.
            DetailAction::OpenMonitor { .. } => {}
            DetailAction::DrillCiRun { run } => self.drill_ci_detail(*run, overlay.as_mut()),
            DetailAction::CiTrigger { .. }
            | DetailAction::CiRerun { .. }
            | DetailAction::CiCancel { .. } => self.spawn_mutation(action),
            DetailAction::CiAutofix { candidate } => self.spawn_autofix(candidate),
            DetailAction::CiRefresh => self.refresh_ci(),
            DetailAction::FetchCalendar {
                year,
                month,
                from,
                to,
            } => self.spawn_calendar_fetch(year, month, from, to),
            DetailAction::FocusWorktree(path) => self.focus_worktree(&path),
            // Intercepted by the loop's Act arm (it owns the workspace-pool /
            // drawer locals this ctx lacks); unreachable here.
            DetailAction::ActivateTarget(_) => {}
            DetailAction::AckAttention {
                path,
                reason,
                since,
                episode,
            } => {
                self.ack_attention(path, reason, since, episode);
                // Drop the row in place: the quieted worktree leaves the list
                // where `x` was pressed (the static snapshot won't rebuild
                // until reopen, and the chip recomputes on the refresh pulse).
                if let Some(ov) = overlay.as_mut() {
                    ov.remove_selected();
                }
            }
            // "Clear all" means one thing everywhere: the inbox's `a`, the
            // overlay's `a`/`R`, and `Alt Shift R` all land in `mark_all_read`,
            // which marks notifications read *and* acks the live needs-you set.
            DetailAction::AckAllAttention => {
                crate::handlers::attention::mark_all_read(self.model, self.refresh_tx, self.waker)
            }
            DetailAction::DismissNotification { id } => {
                self.mutate_notifications(id);
                if let Some(ov) = overlay.as_mut() {
                    ov.remove_selected();
                }
            }
            DetailAction::DismissBatch { ids, acks, keys } => {
                self.ack_attention_many(acks);
                self.mutate_notifications_many(ids);
                if let Some(ov) = overlay.as_mut() {
                    ov.remove_notif_leaves(&keys);
                }
            }
            DetailAction::OpenLogPager => self.open_log_pager(),
            DetailAction::CopyLine(line) => {
                self.model.status = match crate::clipboard::copy(&line) {
                    Ok(()) => "Copying log line to clipboard…".into(),
                    Err(error) => format!("Clipboard copy failed: {error}"),
                };
            }
            // ShowLog drills in place inside the overlay and never reaches the loop.
            DetailAction::ShowLog(_) | DetailAction::ShowNotification { .. } => {}
            // Intercepted by the loop's Act arm (it owns the panel locals);
            // unreachable here.
            DetailAction::OpenMergeQueueSection => {}
            // Intercepted by the loop's Act arm (it owns the fold/drive locals
            // that `CiActionCtx` lacks); unreachable here.
            DetailAction::MergeQueueAction { .. } => {}
            // Intercepted by the loop's Act arm (it owns the confirm-menu
            // slot); unreachable here.
            DetailAction::FleetDown { .. } => {}
        }
        // Retain the overlay only for the in-place actions (CI drill, per-row
        // `x`); every other action has done its side effect and the modal closes.
        keep.then_some(overlay).flatten()
    }

    /// Switch to the open worktree tab at `path` (the common case for a
    /// "worktree ready" notification, which was just created + opened). If it
    /// isn't an open group, say so rather than silently doing nothing.
    fn focus_worktree(&mut self, path: &str) {
        let idx = self.session.worktrees.iter().position(|g| g.path == path);
        match idx {
            Some(i) => {
                self.session.switch_to(i);
                self.focus.zone = Zone::Center;
                crate::run::refresh_tab_model(self.model, self.session, self.sb);
                *self.need_relayout = true;
            }
            None => self.model.status = "That worktree isn't open".into(),
        }
    }

    /// Mark one notification read, off the loop, then pulse a model refresh so
    /// the inbox list + badge counts repaint. ("Clear all" is
    /// [`DetailAction::AckAllAttention`] → `mark_all_read`, the one total-clear
    /// path every surface shares.)
    fn mutate_notifications(&mut self, id: i64) {
        self.mutate_notifications_many(vec![id]);
    }

    /// `mutate_notifications` for a batch: one off-loop DB open and one
    /// refresh pulse for every id (a group or stale dismissal can be hundreds).
    fn mutate_notifications_many(&mut self, ids: Vec<i64>) {
        if ids.is_empty() {
            return;
        }
        let tx = self.refresh_tx.clone();
        let waker = self.waker.clone();
        let epoch = crate::hydrate_feed::issue_notification_write();
        let optimistic = ids.clone();
        tokio::task::spawn_blocking(move || {
            if let Ok(db) = thegn_core::db::Db::open() {
                for id in ids {
                    let _ = db.mark_notification_read(id); // best-effort: DB is a cache
                }
            }
            crate::hydrate_feed::commit_notification_write(epoch);
            if tx.send(RefreshKind::Model).is_ok() {
                let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            }
        });
        // Optimistic: the chip drops on the next frame, not after the rehydrate.
        self.model.panel.mark_read_ids_at(epoch, optimistic);
        self.model.status = "Dismissed notification".into();
    }

    /// Acknowledge (quiet) one worktree's live "Needs you" signal off the loop,
    /// then refresh so the badge / popup drop it. UPSERT → idempotent.
    fn ack_attention(
        &mut self,
        path: String,
        reason: thegn_core::attention::AttentionReason,
        since: Option<i64>,
        episode: thegn_core::attention::Episode,
    ) {
        self.ack_attention_many(vec![crate::detail::notif_tree::AckTarget {
            path,
            reason,
            since,
            episode,
        }]);
    }

    /// `ack_attention` for a batch: one off-loop DB open and one
    /// refresh pulse for every worktree (a group or stale dismissal can be
    /// hundreds).
    fn ack_attention_many(&mut self, targets: Vec<crate::detail::notif_tree::AckTarget>) {
        let targets: Vec<(String, String, Option<i64>, thegn_core::attention::Episode)> = targets
            .into_iter()
            .filter_map(|t| {
                let reason = serde_json::to_string(&t.reason).unwrap_or_default();
                (!reason.is_empty()).then_some((t.path, reason, t.since, t.episode))
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let quieted: Vec<String> = targets.iter().map(|t| t.0.clone()).collect();
        let tx = self.refresh_tx.clone();
        let waker = self.waker.clone();
        tokio::task::spawn_blocking(move || {
            if let Ok(db) = thegn_core::db::Db::open() {
                for (path, reason, since, episode) in &targets {
                    // best-effort: DB is a cache
                    let _ = db.put_attention_ack(path, reason, *since, *episode);
                    // The worktree's inbox rows are the same item seen from the
                    // other side; leaving them unread made a quieted needs-you
                    // entry reappear under Alerts with the ⚑ count unchanged.
                    let _ = db.mark_notifications_read_for_worktree(path); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                    // Same item from the other side: a quieted needs-you worktree
                    // must also lower its live raised hand, or the demand returns
                    // on the very next hydration.
                    // best-effort: DB is a cache
                    let _ = db.clear_session_attention_for_worktree(path);
                }
            }
            if tx.send(RefreshKind::Model).is_ok() {
                let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            }
        });
        // Optimistic: quiet the worktrees in the model now (the rehydrate
        // re-derives the same acks from the DB).
        let set: std::collections::HashSet<&str> = quieted.iter().map(String::as_str).collect();
        self.model
            .panel
            .mark_read_where(|n| set.contains(n.worktree_path.as_str()));
        self.model.sidebar_status.acked.extend(quieted);
    }

    /// Open the raw thegn.log in a pager pane (`$PAGER`, else `less`), scrolled
    /// to the end — fuller scrollback than the modal's bounded tail.
    fn open_log_pager(&mut self) {
        let path = thegn_core::log_view::log_file_path(&self.cfg.log);
        let pager = std::env::var("PAGER").ok();
        let argv = log_pager_argv(pager.as_deref(), &path);
        let focused = self
            .session
            .active_tab()
            .map(|t| t.focused_pane)
            .unwrap_or(0);
        let cwd = crate::run::active_cwd(self.session);
        open_argv_pane(
            self.session,
            self.panes,
            focused,
            &argv,
            cwd.as_deref(),
            self.center,
        );
        self.focus.zone = Zone::Center;
        crate::run::refresh_tab_model(self.model, self.session, self.sb);
        *self.need_relayout = true;
    }

    /// Enter on a panel `Section::Ci` row: open the in-place run drill and
    /// start its off-loop cache-first detail fetch.
    pub(crate) fn open_view_at(
        &mut self,
        cursor: usize,
        overlay: &mut Option<crate::detail::DetailOverlay>,
    ) {
        if let Some(run) = crate::panel::sections::ci::display_runs(&self.model.panel)
            .get(cursor)
            .map(|run| (*run).clone())
        {
            *overlay = Some(crate::detail::overlay_for_run(&run));
            self.drill_ci_detail(run.clone(), overlay.as_mut());
        }
    }

    /// A `Section::Ci` action key; returns whether it was claimed. `v` drills in,
    /// `o` opens the run page, `t` triggers, `r`/`R` re-run (failed/all), `c` confirms cancel,
    /// `g` force-refreshes the run history.
    pub(crate) fn panel_key(
        &mut self,
        key: KeyCode,
        cursor: usize,
        overlay: &mut Option<crate::detail::DetailOverlay>,
        guard: &mut crate::panel::confirm::TwoPress,
        now: std::time::Instant,
    ) -> bool {
        match key {
            KeyCode::Char('v') => {
                self.open_view_at(cursor, overlay);
                true
            }
            KeyCode::Char('g') => {
                self.refresh_ci();
                true
            }
            KeyCode::Char('o') => {
                if let Some(url) = crate::panel::sections::ci::display_runs(&self.model.panel)
                    .get(cursor)
                    .map(|r| r.url.clone())
                    && !url.is_empty()
                {
                    self.model.status = open_status(open_url_detached(&url), || {
                        "Opened CI run in the browser".into()
                    });
                }
                true
            }
            KeyCode::Char('t') => {
                let workflow = crate::panel::sections::ci::display_runs(&self.model.panel)
                    .get(cursor)
                    .map(|run| run.name.clone());
                if let Some(action) = ci_trigger_action(workflow) {
                    self.spawn_mutation(action);
                }
                true
            }
            KeyCode::Char(c @ ('r' | 'R')) => {
                if let Some(action) = ci_key_action(c, self.run_id_at(cursor)) {
                    self.spawn_mutation(action);
                }
                true
            }
            KeyCode::Char('c') => {
                if let Some(run_id) = self.run_id_at(cursor) {
                    if let Err(prompt) = ci_cancel_gate(guard, &run_id, now) {
                        self.model.status = prompt;
                    } else {
                        self.spawn_mutation(DetailAction::CiCancel { run_id });
                    }
                }
                true
            }
            _ => false,
        }
    }
}

fn ci_trigger_action(workflow: Option<String>) -> Option<DetailAction> {
    workflow.map(|workflow| DetailAction::CiTrigger { workflow })
}

fn ci_key_action(key: char, run_id: Option<String>) -> Option<DetailAction> {
    let run_id = run_id?;
    match key {
        'r' => Some(DetailAction::CiRerun {
            run_id,
            failed: true,
        }),
        'R' => Some(DetailAction::CiRerun {
            run_id,
            failed: false,
        }),
        _ => None,
    }
}

pub(crate) fn ci_cancel_gate(
    guard: &mut crate::panel::confirm::TwoPress,
    run_id: &str,
    now: std::time::Instant,
) -> Result<(), String> {
    if guard.confirm(&format!("ci-cancel:{run_id}"), now) {
        Ok(())
    } else {
        Err(crate::panel::confirm::arm_prompt(
            'c',
            &format!("cancel run {}", run_id.chars().take(8).collect::<String>()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_pager_argv_keeps_hostile_path_as_one_literal_argument() {
        let path = std::path::Path::new("/tmp/log dir;$(touch nope)'s/thegn.log");
        let argv = log_pager_argv(Some("pager-tool --quiet"), path);
        assert_eq!(
            argv.iter().map(String::as_str).collect::<Vec<_>>(),
            [
                "pager-tool",
                "--quiet",
                "+G",
                "/tmp/log dir;$(touch nope)'s/thegn.log"
            ]
        );
    }

    #[test]
    fn log_pager_argv_uses_less_for_unset_or_empty_pager() {
        let path = std::path::Path::new("/tmp/log dir/thegn.log");
        for pager in [None, Some(""), Some(" \t ")] {
            assert_eq!(
                log_pager_argv(pager, path)
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["less", "+G", "/tmp/log dir/thegn.log"]
            );
        }
    }

    #[test]
    fn log_pager_path_uses_configured_log_directory() {
        let cfg = thegn_core::config::LogConfig {
            dir: "/tmp/custom logs".to_owned(),
            ..Default::default()
        };
        let path = thegn_core::log_view::log_file_path(&cfg);
        assert_eq!(path, std::path::PathBuf::from("/tmp/custom logs/thegn.log"));
        assert_eq!(
            log_pager_argv(Some("less"), &path)
                .last()
                .map(String::as_str),
            Some("/tmp/custom logs/thegn.log")
        );
    }

    #[test]
    fn explicit_argv_split_target_is_preserved_when_another_pane_is_focused() {
        let mut tab = crate::session::Tab::new("1");
        tab.center = crate::center::CenterTree::Leaf(1);
        tab.focused_pane = 1;
        assert!(tab.split_focused(crate::center::Dir::Row, 2));
        assert!(tab.apply_op(&crate::session::SessionOp::FocusPane { pane: 2 }));

        assert!(split_pane_at(&mut tab, 1, 3));
        assert_eq!(tab.focused_pane, 3);
        let crate::center::CenterTree::Split { children, .. } = &tab.center else {
            panic!("expected a split tree");
        };
        assert!(matches!(
            &children[0].child,
            crate::center::CenterTree::Split { .. }
        ));
    }

    #[test]
    fn proxy_budget_breach_is_notified_without_usage_account_gathering() {
        use thegn_core::store::{ModelProxyStore, NotificationStore};

        let temp = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_at(&temp.path().join("proxy-budget.db")).unwrap();
        let now = thegn_core::util::now_ms();
        db.add_model_proxy_spend("global", 4, 0.0, now, 60_000)
            .unwrap();
        let budget = thegn_core::config::BudgetConfig {
            enabled: true,
            window_secs: 60,
            scopes: std::collections::BTreeMap::from([(
                "global".into(),
                thegn_core::config::BudgetLimit {
                    tokens: Some(5),
                    cost_usd: None,
                },
            )]),
            ..Default::default()
        };
        // This worker accepts only proxy state and budget config; it has no
        // account config or gatherer to call.
        let notification_count = || {
            db.get_all_notifications(100)
                .unwrap()
                .iter()
                .filter(|notification| {
                    notification
                        .source_ref
                        .starts_with("model-proxy-budget:global:")
                })
                .count()
        };

        notify_proxy_budget_breaches_in(&db, &budget);
        assert_eq!(notification_count(), 0, "below-cap poll emits no alert");

        db.add_model_proxy_spend("global", 1, 0.0, now + 1, 60_000)
            .unwrap();
        notify_proxy_budget_breaches_in(&db, &budget);
        assert_eq!(notification_count(), 1, "at-cap poll persists one alert");

        db.add_model_proxy_spend("global", 2, 0.0, now + 2, 60_000)
            .unwrap();
        notify_proxy_budget_breaches_in(&db, &budget);
        assert_eq!(
            notification_count(),
            1,
            "increased spend in the same window does not duplicate the alert"
        );
    }

    /// THE-3359: an account whose usage has not changed for longer than
    /// `history_days` must still have a history point after the poll.
    #[test]
    fn steady_usage_older_than_history_window_still_has_history_after_poll() {
        use thegn_core::store::{UsageSample, UsageStore};

        let temp = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_at(&temp.path().join("usage.db")).unwrap();
        let now = 1_800_000_000;
        let resets_at = Some(now + 3600);
        db.put_usage_samples(&[UsageSample {
            account_key: "claude-fixture".into(),
            window: "5h".into(),
            used_percent: 25.0,
            resets_at,
            sampled_at: now - 10 * 86_400,
        }])
        .unwrap();
        let mut account = thegn_core::usage::AccountUsage::ok(
            "claude",
            "Claude fixture",
            None,
            vec![thegn_core::usage::UsageWindow::new("5h", 25.0, resets_at)],
        );
        account.key = "claude-fixture".into();

        let history = record_usage_history_in_store(
            &db,
            &thegn_core::config::UsageConfig {
                history_days: 7,
                ..Default::default()
            },
            &[account],
            now,
            true,
        );
        assert_eq!(history["claude-fixture#5h"], vec![(now, 25.0)]);
    }

    #[test]
    fn usage_forecast_uses_retained_plateau_endpoint() {
        use thegn_core::store::{UsageSample, UsageStore};

        let temp = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_at(&temp.path().join("usage.db")).unwrap();
        let now = 1_800_000_000;
        let reset = now + 3 * 3600;
        db.put_usage_samples(&[
            UsageSample {
                account_key: "claude-fixture".into(),
                window: "5h".into(),
                used_percent: 40.0,
                resets_at: Some(reset),
                sampled_at: now - 11 * 3600,
            },
            UsageSample {
                account_key: "claude-fixture".into(),
                window: "5h".into(),
                used_percent: 40.0,
                resets_at: Some(reset),
                sampled_at: now - 3600,
            },
            UsageSample {
                account_key: "claude-fixture".into(),
                window: "5h".into(),
                used_percent: 60.0,
                resets_at: Some(reset),
                sampled_at: now,
            },
        ])
        .unwrap();

        let stored = db
            .usage_history("claude-fixture", "5h", now - 24 * 3600)
            .unwrap();
        let points: Vec<(i64, f32)> = stored
            .iter()
            .map(|sample| (sample.sampled_at, sample.used_percent))
            .collect();
        assert_eq!(
            thegn_core::usage::forecast_exhaustion(&points, now, Some(reset)),
            Some(now + 2 * 3600)
        );
    }

    #[test]
    fn usage_retention_prunes_before_equal_sample_deduplication() {
        use thegn_core::store::{UsageSample, UsageStore};

        let temp = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_at(&temp.path().join("usage.db")).unwrap();
        let now = 1_800_000_000;
        let since = now - 7 * 86_400;
        db.put_usage_samples(&[
            UsageSample {
                account_key: "claude-fixture".into(),
                window: "5h".into(),
                used_percent: 25.0,
                resets_at: None,
                sampled_at: since - 1,
            },
            UsageSample {
                account_key: "claude-fixture".into(),
                window: "5h".into(),
                used_percent: 25.0,
                resets_at: None,
                sampled_at: since + 1,
            },
        ])
        .unwrap();
        let mut account = thegn_core::usage::AccountUsage::ok(
            "claude",
            "Claude fixture",
            None,
            vec![thegn_core::usage::UsageWindow::new("5h", 25.0, None)],
        );
        account.key = "claude-fixture".into();

        let history = record_usage_history_in_store(
            &db,
            &thegn_core::config::UsageConfig {
                history_days: 7,
                ..Default::default()
            },
            &[account],
            now,
            true,
        );
        assert_eq!(
            history["claude-fixture#5h"],
            vec![(since + 1, 25.0), (now, 25.0)]
        );
    }

    #[test]
    fn undated_codex_keeps_existing_history_without_recording_a_poll_sample() {
        use thegn_core::store::{UsageSample, UsageStore};

        let temp = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_at(&temp.path().join("usage.db")).unwrap();
        let now = 1_800_000_000;
        db.put_usage_samples(&[UsageSample {
            account_key: "codex-fixture".into(),
            window: "session".into(),
            used_percent: 31.0,
            resets_at: None,
            sampled_at: now - 60,
        }])
        .unwrap();
        let mut codex = thegn_core::usage::AccountUsage::ok(
            "codex",
            "Codex fixture",
            None,
            vec![thegn_core::usage::UsageWindow::new("session", 42.0, None)],
        );
        codex.key = "codex-fixture".into();
        codex.observed_at = None;

        let history = record_usage_history_in_store(
            &db,
            &thegn_core::config::UsageConfig {
                history_days: 7,
                ..Default::default()
            },
            &[codex.clone()],
            now,
            true,
        );
        assert_eq!(history["codex-fixture#session"], vec![(now - 60, 31.0)]);
        assert_eq!(
            db.usage_history("codex-fixture", "session", now - 7 * 86_400)
                .unwrap()
                .len(),
            1
        );
        let view = thegn_core::usage_view::build(
            &[codex],
            &history,
            &thegn_core::usage_view::ViewOpts {
                now,
                warn_percent: 70.0,
                crit_percent: 90.0,
                peak_only: false,
            },
        );
        assert_eq!(
            view.accounts[0].rows[0].history_key,
            "codex-fixture#session"
        );
    }

    #[test]
    fn usage_token_rollup_waits_until_startup_window_has_passed() {
        let started = std::time::Instant::now();
        assert!(
            !usage_rollup_due_at(
                started,
                None,
                started + ROLLUP_STARTUP_DELAY - std::time::Duration::from_secs(1)
            ),
            "the rollup must not be due during the first minute"
        );
        assert!(usage_rollup_due_at(
            started,
            None,
            started + ROLLUP_STARTUP_DELAY
        ));
    }

    #[test]
    fn usage_token_rollup_respects_hourly_interval_after_startup() {
        let started = std::time::Instant::now();
        let first = started + ROLLUP_STARTUP_DELAY;
        assert!(usage_rollup_due_at(started, None, first));
        assert!(!usage_rollup_due_at(
            started,
            Some(first),
            first + ROLLUP_INTERVAL - std::time::Duration::from_secs(1)
        ));
        assert!(usage_rollup_due_at(
            started,
            Some(first),
            first + ROLLUP_INTERVAL
        ));
    }

    #[test]
    fn failed_usage_token_rollup_does_not_consume_hourly_interval() {
        let started = std::time::Instant::now();
        let first = started + ROLLUP_STARTUP_DELAY;
        let mut schedule = UsageRollupSchedule::default();
        assert!(usage_rollup_begin_at(&mut schedule, started, first));
        assert!(!usage_rollup_begin_at(&mut schedule, started, first));
        usage_rollup_finish_at(&mut schedule, first, false);
        assert!(usage_rollup_begin_at(&mut schedule, started, first));
        usage_rollup_finish_at(&mut schedule, first, true);
        assert!(!usage_rollup_begin_at(&mut schedule, started, first));
        assert!(usage_rollup_begin_at(
            &mut schedule,
            started,
            first + ROLLUP_INTERVAL
        ));
    }

    #[test]
    fn unwound_usage_token_rollup_releases_reservation_for_next_gather() {
        let started = std::time::Instant::now();
        let first = started + ROLLUP_STARTUP_DELAY;
        let schedule = std::sync::Mutex::new(UsageRollupSchedule::default());
        assert!(usage_rollup_begin_at(
            &mut schedule.lock().unwrap(),
            started,
            first
        ));
        let _ = std::panic::catch_unwind(|| {
            let _reservation = UsageRollupReservation::new(&schedule);
            panic!("simulate a token rollup panic");
        });
        assert!(usage_rollup_begin_at(
            &mut schedule.lock().unwrap(),
            started,
            first
        ));
    }

    #[test]
    fn ci_lower_r_reruns_failed_upper_r_reruns_all() {
        assert!(matches!(
            ci_key_action('r', Some("run".into())),
            Some(DetailAction::CiRerun { failed: true, .. })
        ));
        assert!(matches!(
            ci_key_action('R', Some("run".into())),
            Some(DetailAction::CiRerun { failed: false, .. })
        ));
    }

    #[test]
    fn ci_rerun_scope_maps_keys_to_supported_scopes() {
        let gitlab = thegn_core::ci::CiCaps {
            rerun: true,
            rerun_failed_or_canceled: true,
            ..thegn_core::ci::CiCaps::default()
        };
        assert_eq!(
            ci_rerun_scope(&gitlab, true),
            Ok((
                thegn_core::ci::RerunScope::FailedOrCanceled,
                Some("ci: this provider retries failed and canceled jobs together")
            ))
        );
        assert_eq!(
            ci_rerun_scope(&gitlab, false),
            Err(
                "ci: this provider can't re-run every job — r retries its failed and canceled jobs"
            )
        );

        let github = thegn_core::ci::CiCaps {
            rerun: true,
            rerun_all: true,
            rerun_failed: true,
            ..thegn_core::ci::CiCaps::default()
        };
        assert_eq!(
            ci_rerun_scope(&github, true),
            Ok((thegn_core::ci::RerunScope::Failed, None))
        );
        assert_eq!(
            ci_rerun_scope(&github, false),
            Ok((thegn_core::ci::RerunScope::All, None))
        );
    }

    #[test]
    fn ci_rerun_scope_refuses_when_no_scope_is_supported() {
        assert_eq!(
            ci_rerun_scope(&thegn_core::ci::CiCaps::default(), true),
            Err("ci: this provider can't re-run failed jobs")
        );
        assert_eq!(
            ci_rerun_scope(&thegn_core::ci::CiCaps::default(), false),
            Err("ci: this provider can't re-run runs")
        );
    }

    #[test]
    fn ci_cancel_requires_a_second_press_for_the_same_run() {
        let mut guard = crate::panel::confirm::TwoPress::default();
        let now = std::time::Instant::now();
        assert!(
            ci_cancel_gate(&mut guard, "12345678-rest", now)
                .unwrap_err()
                .contains("12345678")
        );
        assert!(
            ci_cancel_gate(
                &mut guard,
                "12345678-rest",
                now + std::time::Duration::from_secs(1),
            )
            .is_ok()
        );
    }

    #[test]
    fn rerun_without_pr_is_refused() {
        assert_eq!(
            pr_rerun_refusal(&crate::panel::PanelData::default()),
            Some("No pull request: nothing to re-run")
        );
    }

    #[test]
    fn pr_merge_request_pins_panel_number_and_head() {
        let panel = crate::panel::PanelData {
            pr: Some(crate::panel::PrSummary {
                number: 17,
                title: "Review".into(),
                state: "OPEN".into(),
                url: "https://github.com/acme/repo/pull/17".into(),
                is_draft: false,
                review_decision: None,
            }),
            pr_head_oid: "0123456789abcdef0123456789abcdef01234567".into(),
            ..Default::default()
        };
        assert_eq!(
            pr_merge_request(&panel, thegn_core::forge::model::MergeMethod::Squash),
            Ok(crate::pr_view::PrViewAction::Merge {
                method: thegn_core::forge::model::MergeMethod::Squash,
                number: 17,
                expected_head: "0123456789abcdef0123456789abcdef01234567".into(),
            })
        );
    }

    #[test]
    fn pr_merge_request_without_head_is_refused() {
        let refusal = "PR head unknown; refresh the panel before merging";
        assert_eq!(
            pr_merge_request(
                &crate::panel::PanelData::default(),
                thegn_core::forge::model::MergeMethod::Squash
            ),
            Err(refusal)
        );
        let panel = crate::panel::PanelData {
            pr: Some(crate::panel::PrSummary {
                number: 17,
                title: "Review".into(),
                state: "OPEN".into(),
                url: "https://github.com/acme/repo/pull/17".into(),
                is_draft: false,
                review_decision: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            pr_merge_request(&panel, thegn_core::forge::model::MergeMethod::Squash),
            Err(refusal)
        );
    }

    #[test]
    fn pr_review_request_pins_panel_number_and_head() {
        let panel = crate::panel::PanelData {
            pr: Some(crate::panel::PrSummary {
                number: 17,
                title: "Review".into(),
                state: "OPEN".into(),
                url: "https://github.com/acme/repo/pull/17".into(),
                is_draft: false,
                review_decision: None,
            }),
            pr_head_oid: "0123456789abcdef0123456789abcdef01234567".into(),
            ..Default::default()
        };
        assert_eq!(
            pr_review_target(&panel),
            Ok((17, "0123456789abcdef0123456789abcdef01234567".into()))
        );
        let zero_number = crate::panel::PanelData {
            pr: Some(crate::panel::PrSummary {
                number: 0,
                title: "Review".into(),
                state: "OPEN".into(),
                url: "https://github.com/acme/repo/pull/17".into(),
                is_draft: false,
                review_decision: None,
            }),
            pr_head_oid: "0123456789abcdef0123456789abcdef01234567".into(),
            ..Default::default()
        };
        assert_eq!(
            pr_review_target(&zero_number),
            Err("PR head unknown; refresh the panel before approving")
        );
    }

    #[test]
    fn pr_review_request_without_head_is_refused() {
        let refusal = "PR head unknown; refresh the panel before approving";
        assert_eq!(
            pr_review_target(&crate::panel::PanelData::default()),
            Err(refusal)
        );
        let panel = crate::panel::PanelData {
            pr: Some(crate::panel::PrSummary {
                number: 17,
                title: "Review".into(),
                state: "OPEN".into(),
                url: "https://github.com/acme/repo/pull/17".into(),
                is_draft: false,
                review_decision: None,
            }),
            ..Default::default()
        };
        assert_eq!(pr_review_target(&panel), Err(refusal));
    }

    #[test]
    fn pr_merge_blockers_reports_failure_review_and_unresolved_thread() {
        let blocked = crate::panel::PanelData {
            pr: Some(crate::panel::PrSummary {
                number: 7,
                title: "Review".into(),
                state: "OPEN".into(),
                url: "https://github.com/acme/repo/pull/7".into(),
                is_draft: false,
                review_decision: Some("CHANGES_REQUESTED".into()),
            }),
            checks: vec![crate::panel::CheckLine {
                name: "unit tests".into(),
                state: crate::panel::CheckState::Fail,
                duration_secs: None,
                details_url: None,
            }],
            threads: vec![thegn_core::forge::model::ReviewThreadRow {
                resolved: false,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(pr_merge_blockers(&blocked).len(), 3);
        assert!(
            pr_merge_blockers(&blocked)
                .iter()
                .any(|line| line.contains("unit tests"))
        );
        let clear = crate::panel::PanelData {
            pr: Some(crate::panel::PrSummary {
                number: 7,
                title: "Review".into(),
                state: "OPEN".into(),
                url: "https://github.com/acme/repo/pull/7".into(),
                is_draft: false,
                review_decision: None,
            }),
            checks: vec![crate::panel::CheckLine {
                name: "unit tests".into(),
                state: crate::panel::CheckState::Pass,
                duration_secs: None,
                details_url: None,
            }],
            ..Default::default()
        };
        assert!(pr_merge_blockers(&clear).is_empty());
    }

    #[test]
    fn windows_opener_uses_fileprotocolhandler_with_url_as_one_arg() {
        let tpl = os_opener_for("windows");
        assert_eq!(tpl, vec!["rundll32", "url.dll,FileProtocolHandler"]);
        let argv = thegn_core::url_launch::build_argv(&tpl, "https://a.test/x?a=1,2");
        assert_eq!(argv.len(), 3);
        assert_eq!(argv[2], "https://a.test/x?a=1,2");
        assert_eq!(os_opener_for("macos"), vec!["open"]);
        assert_eq!(os_opener_for("linux"), vec!["xdg-open"]);
    }

    #[test]
    fn opener_candidates_follow_the_documented_order() {
        let sv = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // Explicit config is one command, with args, and final (no fallback).
        assert_eq!(
            opener_candidates(" firefox --new-window %s ", Some("w3m")).unwrap(),
            vec![sv(&["firefox", "--new-window", "%s"])]
        );
        // $BROWSER fallbacks in order, then the OS opener.
        let c = opener_candidates("", Some("w3m -dump:lynx")).unwrap();
        assert_eq!(c.len(), 3);
        assert_eq!(c[0], sv(&["w3m", "-dump"]));
        assert_eq!(c[1], sv(&["lynx"]));
        assert_eq!(c[2], os_opener());
        // Blank or unset $BROWSER is just the OS opener.
        assert_eq!(
            opener_candidates("", Some("  ")).unwrap(),
            vec![os_opener()]
        );
        assert_eq!(opener_candidates("", None).unwrap(), vec![os_opener()]);
        // Malformed template is refused, not guessed at.
        assert!(matches!(
            opener_candidates("ff 'x", None),
            Err(OpenError::Template(_))
        ));
        assert_eq!(
            opener_candidates("", Some("ff 'x")).unwrap(),
            vec![os_opener()]
        );
    }

    #[test]
    fn open_url_refuses_bad_urls_and_reports_spawn_failure() {
        assert!(matches!(
            open_url_with("file:///etc/passwd", "true"),
            Err(OpenError::Url(_))
        ));
        // A missing executable is a failure, never a silent "Opened".
        let r = open_url_with("https://example.com/", "/nonexistent/thegn-no-such-browser");
        assert_eq!(r, Err(OpenError::Spawn));
        assert!(open_status(r, || "Opened".into()).starts_with("Could not open link"));
        assert_eq!(open_status(Ok(()), || "Opened".into()), "Opened");
        // Path with spaces + placeholder, no shell: spawn of a missing path fails.
        assert_eq!(
            open_url_with("https://example.com/", "'/no such dir/br' --u=%s"),
            Err(OpenError::Spawn)
        );
        if cfg!(unix) {
            assert_eq!(open_url_with("https://example.com/", "true"), Ok(()));
        }
        for e in [
            OpenError::Spawn,
            OpenError::Url(thegn_core::url_launch::UrlRejection::Scheme),
        ] {
            assert!(!e.label().is_empty());
        }
    }

    #[test]
    fn status_for_describes_ci_mutations_only() {
        assert_eq!(
            status_for(&DetailAction::CiTrigger {
                workflow: "release.yml".into()
            }),
            "Triggering selected CI workflow…"
        );
        assert_eq!(
            status_for(&DetailAction::CiRerun {
                run_id: "1".into(),
                failed: true
            }),
            "Re-running failed CI jobs…"
        );
        assert_eq!(
            status_for(&DetailAction::CiRerun {
                run_id: "1".into(),
                failed: false
            }),
            "Re-running CI…"
        );
        assert_eq!(
            status_for(&DetailAction::CiCancel { run_id: "1".into() }),
            "Cancelling CI run…"
        );
        // A non-mutation action has no transient status.
        assert_eq!(status_for(&DetailAction::CiRefresh), "");
    }

    #[test]
    fn ci_trigger_requires_a_currently_selected_workflow() {
        assert_eq!(ci_trigger_action(None), None);
        assert_eq!(
            ci_trigger_action(Some("build.yml".into())),
            Some(DetailAction::CiTrigger {
                workflow: "build.yml".into()
            })
        );
    }

    #[test]
    fn headless_handoff_menu_requires_an_explicit_confirmation() {
        let mut menu = headless_handoff_confirm_menu();
        assert_eq!(menu.tag, crate::menu::MenuKindTag::Confirm);
        assert!(matches!(
            menu.handle_key(&KeyCode::Char('y'), Modifiers::NONE),
            crate::menu::MenuOutcome::Pick(crate::menu::MenuChoice::Confirm {
                tag: "pr-review-handoff",
                ..
            })
        ));

        let mut cancelled = headless_handoff_confirm_menu();
        assert_eq!(
            cancelled.handle_key(&KeyCode::Char('n'), Modifiers::NONE),
            crate::menu::MenuOutcome::Pick(crate::menu::MenuChoice::Dismiss)
        );
    }

    #[test]
    fn review_identity_uses_local_branch_when_remote_head_name_differs() {
        let mut panel = crate::panel::PanelData {
            branch: "local/topic".into(),
            pr: Some(crate::panel::PrSummary {
                number: 27,
                title: "Review".into(),
                state: "OPEN".into(),
                url: "https://github.com/acme/widget/pull/27".into(),
                is_draft: false,
                review_decision: None,
            }),
            pr_head_oid: "head-27".into(),
            ..Default::default()
        };
        let local_snapshot = thegn_core::review::PrReviewSnapshot {
            branch: "local/topic".into(),
            pr_number: 27,
            head_oid: "head-27".into(),
            ..Default::default()
        };
        assert!(review_snapshot_matches_panel(&panel, &local_snapshot));

        // A provider's remote head ref is not the local cache identity and is
        // rejected rather than being silently attached to this checkout.
        panel.branch = "local/topic".into();
        let remote_named_snapshot = thegn_core::review::PrReviewSnapshot {
            branch: "fork/topic".into(),
            ..local_snapshot
        };
        assert!(!review_snapshot_matches_panel(
            &panel,
            &remote_named_snapshot
        ));
    }

    /// THE-3522: `[[actions]] floating` / `close_on_exit` were parsed and then
    /// ignored — every shell action ran as an invisible background process,
    /// so `run = "lazygit"` never got a terminal. `floating` (the default) now
    /// plans a visible pane; `close_on_exit = false` holds it open.
    #[test]
    fn shell_action_launch_honours_floating_and_close_on_exit() {
        use super::{ShellActionLaunch, shell_action_launch};
        // Default: a pane receives the complete shell line, including operators.
        assert_eq!(
            shell_action_launch("/bin/bash", "git status && git diff", true, true),
            ShellActionLaunch::Pane(vec![
                "/bin/bash".into(),
                "-c".into(),
                "git status && git diff".into()
            ])
        );
        // Not floating: today's detached background run.
        assert_eq!(
            shell_action_launch("/bin/bash", "make fmt", false, true),
            ShellActionLaunch::Background(vec!["/bin/bash".into(), "-c".into(), "make fmt".into()])
        );
        // Held: the user's shell runs the command, then the pane waits.
        let ShellActionLaunch::Pane(argv) =
            shell_action_launch("/usr/bin/fish", "  git log  ", true, false)
        else {
            panic!("a floating action must plan a pane");
        };
        assert_eq!(argv[0], "/bin/sh");
        assert!(argv[2].starts_with("\"$0\" -lc \"$1\";"), "{argv:?}");
        assert!(argv[2].contains("read -r _"), "{argv:?}");
        assert_eq!(&argv[3..], ["/usr/bin/fish", "  git log  "]);
        let ShellActionLaunch::Pane(pwsh) = shell_action_launch("pwsh", "git log", true, false)
        else {
            panic!("expected a PowerShell pane");
        };
        assert!(pwsh[3].contains("Read-Host"), "{pwsh:?}");
        let ShellActionLaunch::Pane(cmd) = shell_action_launch("cmd.exe", "git log", true, false)
        else {
            panic!("expected a cmd pane");
        };
        assert_eq!(cmd[1], "/C");
        assert!(cmd[2].contains("%%errorlevel%%"), "{cmd:?}");
        assert!(cmd[2].contains("set /p="), "{cmd:?}");
    }

    #[test]
    fn shell_action_dispatch_uses_pane_and_background_placements() {
        use super::{
            ShellActionDispatch, ShellActionLaunch, dispatch_shell_action, shell_action_launch,
        };
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::channel(8);
        let mut panes = crate::panes::Panes::new(pane_tx);
        panes.insert_test_pane(7);
        let mut session = crate::session::Session {
            id: "dispatch-test".into(),
            worktrees: vec![crate::session::WorktreeGroup::new(
                "test/home",
                crate::session::GroupKind::Home,
                "/tmp/dispatch-test",
            )],
            active: 0,
        };
        session.worktrees[0].tabs[0].center = crate::center::CenterTree::Leaf(7);
        session.worktrees[0].tabs[0].focused_pane = 7;

        let pane = dispatch_shell_action(
            shell_action_launch("/bin/sh", "sleep 5", true, true),
            &mut session,
            &mut panes,
            None,
            crate::compositor::Rect::full(0, 0),
        );
        let ShellActionDispatch::Pane(pane_id) = pane else {
            panic!("default custom action must open a pane");
        };
        assert!(panes.table.contains_key(&pane_id));
        assert!(
            session
                .active_tab()
                .unwrap()
                .center
                .pane_ids()
                .contains(&pane_id)
        );

        let pane_count = panes.table.len();
        assert!(matches!(
            dispatch_shell_action(
                shell_action_launch("/bin/sh", "true", false, true),
                &mut session,
                &mut panes,
                None,
                crate::compositor::Rect::full(0, 0),
            ),
            ShellActionDispatch::Background
        ));
        assert_eq!(panes.table.len(), pane_count);

        let held = shell_action_launch("/bin/sh", "printf held", true, false);
        assert!(matches!(&held, ShellActionLaunch::Pane(_)));
        let held = dispatch_shell_action(
            held,
            &mut session,
            &mut panes,
            None,
            crate::compositor::Rect::full(0, 0),
        );
        let ShellActionDispatch::Pane(held_id) = held else {
            panic!("held custom action must open a pane");
        };
        assert!(panes.table.contains_key(&held_id));
        assert!(
            session
                .active_tab()
                .unwrap()
                .center
                .pane_ids()
                .contains(&held_id)
        );
    }

    /// The hold wrapper really runs the command, keeps going after it fails,
    /// and reports its status before waiting for Enter.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test waits on a short child, not the event loop"
    )]
    fn held_shell_action_reports_status_then_waits_for_enter() {
        if !cfg!(unix) {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("child-exited");
        let run = format!(
            "echo hi; : > {}; exit 3",
            thegn_core::util::sh_quote(&marker.to_string_lossy())
        );
        let super::ShellActionLaunch::Pane(argv) =
            super::shell_action_launch("/bin/sh", &run, true, false)
        else {
            panic!("expected a pane");
        };
        let mut child = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("run held wrapper");
        for _ in 0..100 {
            if marker.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(marker.exists(), "child did not reach its exit marker");
        assert!(child.try_wait().expect("check held wrapper").is_none());
        use std::io::Write as _;
        child
            .stdin
            .take()
            .expect("wrapper stdin")
            .write_all(b"\n")
            .expect("send Enter");
        let out = child.wait_with_output().expect("wait for held wrapper");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("hi"), "{stdout}");
        assert!(stdout.contains("[exited 3"), "{stdout}");
    }

    /// THE-3522: detached editor / background launches inherited the TUI's
    /// tty, so `code: command not found` painted over the frame. Every stdio
    /// stream of the detached shell must be `/dev/null`.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test waits on a short child, not the event loop"
    )]
    fn detached_shell_command_nulls_stdio() {
        // Reads the shell's own fds through procfs.
        if !cfg!(target_os = "linux") {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("fds");
        let line = format!(
            "readlink /proc/$$/fd/0 /proc/$$/fd/1 /proc/$$/fd/2 > '{}'",
            out.display()
        );
        let status = super::detached_shell_command(&line, Some(dir.path()))
            .status()
            .expect("run detached shell");
        assert!(status.success());
        let fds = std::fs::read_to_string(&out).expect("fd report");
        let fds: Vec<&str> = fds.lines().collect();
        assert_eq!(fds, ["/dev/null", "/dev/null", "/dev/null"], "{fds:?}");
    }

    /// The shared reaper must actually reap, and must not park a thread per
    /// child (THE-448).
    ///
    /// Drives `spawn_detached_reaped_with` against a reaper channel this test
    /// owns, so it asserts the real handoff rather than a stand-in — and counts
    /// live `/proc` children, because the defect is precisely that a handle was
    /// never waited on.
    #[test]
    fn detached_children_are_reaped_without_a_thread_each() {
        // No procfs, no observation.
        if !cfg!(target_os = "linux") {
            return;
        }
        fn own_children() -> usize {
            let me = std::process::id();
            let Ok(entries) = std::fs::read_dir("/proc") else {
                return 0;
            };
            entries
                .filter_map(Result::ok)
                .filter(|e| {
                    std::fs::read_to_string(e.path().join("stat"))
                        .ok()
                        .and_then(|st| {
                            let (_, rest) = st.rsplit_once(") ")?;
                            rest.split_whitespace().nth(1)?.parse::<u32>().ok()
                        })
                        == Some(me)
                })
                .count()
        }

        let threads_before = std::fs::read_dir("/proc/self/task")
            .map(|d| d.count())
            .unwrap_or(0);
        let children_before = own_children();

        // A private reaper with the same loop shape as the shared one: block
        // when empty, poll while holding.
        let (tx, rx) = std::sync::mpsc::channel::<std::process::Child>();
        let worker = std::thread::spawn(move || {
            let mut held: Vec<std::process::Child> = Vec::new();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                match rx.recv_timeout(std::time::Duration::from_millis(50)) {
                    Ok(c) => held.push(c),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) if held.is_empty() => {
                        return;
                    }
                    Err(_) => {}
                }
                held.retain_mut(|c| !matches!(c.try_wait(), Ok(Some(_)) | Err(_)));
                if held.is_empty() && std::time::Instant::now() > deadline {
                    return;
                }
            }
        });

        // Several short-lived children at once: the old implementation would
        // have parked one thread per child.
        for _ in 0..5 {
            let mut cmd = std::process::Command::new("true");
            cmd.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            assert!(super::spawn_detached_reaped_with(cmd, &tx), "spawn failed");
        }
        drop(tx);
        worker.join().expect("reaper thread");

        let children_after = own_children();
        assert!(
            children_after <= children_before,
            "detached children were not reaped (before={children_before}, after={children_after})"
        );
        let threads_after = std::fs::read_dir("/proc/self/task")
            .map(|d| d.count())
            .unwrap_or(0);
        assert!(
            threads_after <= threads_before + 1,
            "reaping 5 children should cost at most ONE thread, not one each \
             (before={threads_before}, after={threads_after})"
        );
    }

    fn ci_detail_token(worktree: &str, run_id: &str) -> crate::ci_flight::FlightToken {
        crate::ci_flight::FlightToken {
            key: crate::ci_flight::FlightKey {
                active_path: Some(worktree.into()),
                run_id: Some(run_id.into()),
                kind: crate::ci_flight::FlightKind::RunDetail,
                generation: None,
            },
            force: false,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    #[test]
    fn ci_detail_flight_key_includes_schedule_generation() {
        let current = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(7));
        let key = ci_detail_flight_key(std::path::Path::new("/wt"), "run-1", Some((current, 42)));
        assert_eq!(key.generation, Some(42));
    }

    #[test]
    fn ci_action_busy_warning_explains_the_two_refusal_causes() {
        assert_eq!(
            CI_ACTION_NOT_STARTED_MESSAGE,
            "ci: another CI action is running (or thegn is quitting); CI action not started"
        );
    }

    #[test]
    fn ci_detail_flight_joins_repeats_and_hands_off_a_new_run() {
        let mut flight = crate::ci_flight::CiFlight::default();
        assert_eq!(
            flight.submit(ci_detail_token("/wt", "run-1")),
            crate::ci_flight::FlightAdmission::Started
        );
        assert_eq!(
            flight.submit(ci_detail_token("/wt", "run-1")),
            crate::ci_flight::FlightAdmission::Busy
        );
        let next = ci_detail_token("/wt", "run-2");
        let cancel = std::sync::Arc::clone(&next.cancel);
        assert_eq!(
            flight.submit(next),
            crate::ci_flight::FlightAdmission::Queued
        );
        assert!(!cancel.load(std::sync::atomic::Ordering::Relaxed));
        let latest = ci_detail_token("/wt", "run-1");
        assert_eq!(
            flight.submit(latest),
            crate::ci_flight::FlightAdmission::Queued
        );
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(
            flight.finish().expect("queued run").key.run_id.as_deref(),
            Some("run-1")
        );
    }

    /// Minimal `CiProvider` for the drill log loop (shape copied from
    /// `ci_refresh`'s private `FakeCi`). Counts `logs` calls and can set the
    /// drill's cancel flag from inside its first call.
    struct DrillFakeCi {
        log_calls: std::sync::atomic::AtomicUsize,
        cancel_on_logs: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    }

    impl DrillFakeCi {
        fn new() -> Self {
            Self {
                log_calls: std::sync::atomic::AtomicUsize::new(0),
                cancel_on_logs: None,
            }
        }

        fn calls(&self) -> usize {
            self.log_calls.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    impl thegn_svc::ci::CiProvider for DrillFakeCi {
        fn system(&self) -> thegn_core::ci::CiSystem {
            thegn_core::ci::CiSystem::GithubActions
        }

        fn runs(
            &self,
            _: &thegn_core::remote::GitLoc,
            _: Option<&str>,
            _: usize,
        ) -> Result<thegn_svc::ci::CiRunList, thegn_core::ci::CiError> {
            Ok(thegn_svc::ci::CiRunList {
                runs: Vec::new(),
                discarded_rows: 0,
            })
        }

        fn run_detail(
            &self,
            _: &thegn_core::remote::GitLoc,
            _: &str,
        ) -> Result<thegn_svc::ci::CiRunDetail, thegn_core::ci::CiError> {
            Err(thegn_core::ci::CiError::NotFound)
        }

        fn logs(
            &self,
            _: &thegn_core::remote::GitLoc,
            _: &str,
            job_id: &str,
        ) -> Result<thegn_core::ci::CiLog, thegn_core::ci::CiError> {
            self.log_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(cancel) = self.cancel_on_logs.as_ref() {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(thegn_core::ci::CiLog {
                text: format!("fetched {job_id}\n"),
                truncated: false,
            })
        }

        fn workflows(
            &self,
            _: &thegn_core::remote::GitLoc,
        ) -> Result<Vec<thegn_core::ci::CiWorkflow>, thegn_core::ci::CiError> {
            Ok(Vec::new())
        }

        fn trigger(
            &self,
            _: &thegn_core::remote::GitLoc,
            _: &str,
            _: &[(String, String)],
        ) -> Result<(), thegn_core::ci::CiError> {
            Err(thegn_core::ci::CiError::NotConfigured)
        }

        fn rerun(
            &self,
            _: &thegn_core::remote::GitLoc,
            _: &str,
            _: thegn_core::ci::RerunScope,
        ) -> Result<(), thegn_core::ci::CiError> {
            Err(thegn_core::ci::CiError::NotConfigured)
        }

        fn cancel(
            &self,
            _: &thegn_core::remote::GitLoc,
            _: &str,
        ) -> Result<(), thegn_core::ci::CiError> {
            Err(thegn_core::ci::CiError::NotConfigured)
        }

        fn caps(&self) -> thegn_core::ci::CiCaps {
            thegn_core::ci::CiCaps::default()
        }
    }

    impl thegn_core::seam::Probe for DrillFakeCi {
        fn probe(&self) -> thegn_core::seam::ProbeReport {
            thegn_core::seam::ProbeReport::new("ci", "fake", thegn_core::seam::Availability::Ready)
                .with_caps(&thegn_core::ci::CiCaps::default())
        }
    }

    fn drill_job(id: &str) -> thegn_core::ci::CiJob {
        thegn_core::ci::CiJob {
            id: id.to_string(),
            name: format!("{id} name"),
            state: thegn_core::ci::CiState::Fail,
            ..thegn_core::ci::CiJob::default()
        }
    }

    fn drill_entry(job: &thegn_core::ci::CiJob, text: &str) -> thegn_core::ci_log::CiLogEntry {
        thegn_core::ci_log::CiLogEntry::new(
            "/wt-drill",
            "run-drill",
            &job.id,
            &job.name,
            text,
            50,
            8192,
            0,
        )
    }

    fn drill_fresh(
        job: &thegn_core::ci::CiJob,
        log: thegn_core::ci::CiLog,
    ) -> thegn_core::ci_log::CiLogEntry {
        drill_entry(job, &log.text)
    }

    fn no_cache(_: &thegn_core::ci::CiJob) -> Option<thegn_core::ci_log::CiLogEntry> {
        None
    }

    fn drill_params<'a>(
        client: &'a DrillFakeCi,
        loc: &'a thegn_core::remote::GitLoc,
        jobs: &'a [&'a thegn_core::ci::CiJob],
        cached: &'a DrillCachedLog<'a>,
        deadline: std::time::Instant,
        cancel: &'a std::sync::atomic::AtomicBool,
    ) -> DrillLogParams<'a> {
        DrillLogParams {
            client: Some(client),
            loc,
            run_id: "run-drill",
            jobs,
            cached,
            fresh: &drill_fresh,
            deadline,
            cancel,
            log_tail_lines: 50,
            log_max_bytes: 8192,
        }
    }

    #[test]
    fn ci_detail_drill_stops_fetching_logs_after_wall() {
        let fake = DrillFakeCi::new();
        let loc = thegn_core::remote::GitLoc::Local("/wt-drill".into());
        let (a, b) = (drill_job("a"), drill_job("b"));
        let jobs = [&a, &b];
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        let logs = collect_drill_logs(&drill_params(&fake, &loc, &jobs, &no_cache, past, &cancel));
        assert_eq!(fake.calls(), 0, "no provider log fetch after the wall");
        assert!(!logs.cancelled);
        assert!(logs.log_entries.is_empty());
        assert!(logs.log_tail.is_empty(), "{:?}", logs.log_tail);
        assert_eq!(
            logs.log_summary.as_deref(),
            Some(
                "\u{2500}\u{2500} served logs for 0 of 2 failed jobs (time limit) \u{2500}\u{2500}"
            )
        );
    }

    #[test]
    fn ci_detail_drill_serves_cache_after_wall() {
        let fake = DrillFakeCi::new();
        let loc = thegn_core::remote::GitLoc::Local("/wt-drill".into());
        let (a, b) = (drill_job("a"), drill_job("b"));
        let jobs = [&a, &b];
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        let cached = |job: &thegn_core::ci::CiJob| {
            (job.id == "b").then(|| drill_entry(job, "cached tail\n"))
        };
        let logs = collect_drill_logs(&drill_params(&fake, &loc, &jobs, &cached, past, &cancel));
        assert_eq!(fake.calls(), 0);
        assert_eq!(
            logs.log_entries
                .iter()
                .map(|entry| entry.job_id.as_str())
                .collect::<Vec<&str>>(),
            ["b"]
        );
        assert!(logs.log_tail.iter().any(|line| line == "cached tail"));
        assert_eq!(
            logs.log_summary.as_deref(),
            Some(
                "\u{2500}\u{2500} served logs for 1 of 2 failed jobs (time limit) \u{2500}\u{2500}"
            )
        );
    }

    #[test]
    fn ci_detail_drill_fetches_every_job_before_wall() {
        let fake = DrillFakeCi::new();
        let loc = thegn_core::remote::GitLoc::Local("/wt-drill".into());
        let (a, b) = (drill_job("a"), drill_job("b"));
        let jobs = [&a, &b];
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let future = std::time::Instant::now() + CI_DETAIL_WALL;
        let logs = collect_drill_logs(&drill_params(
            &fake, &loc, &jobs, &no_cache, future, &cancel,
        ));
        assert_eq!(fake.calls(), 2);
        assert_eq!(logs.log_entries.len(), 2);
        assert!(!logs.log_tail.iter().any(|line| line.contains("time limit")));
    }

    #[test]
    fn ci_detail_drill_reports_failed_jobs_beyond_log_job_limit() {
        let fake = DrillFakeCi::new();
        let loc = thegn_core::remote::GitLoc::Local("/wt-drill".into());
        let jobs = (0..CI_DETAIL_MAX_LOG_JOBS + 2)
            .map(|index| drill_job(&format!("job-{index}")))
            .collect::<Vec<_>>();
        let job_refs = jobs.iter().collect::<Vec<_>>();
        let cached = |job: &thegn_core::ci::CiJob| Some(drill_entry(job, "cached tail\n"));
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let future = std::time::Instant::now() + CI_DETAIL_WALL;
        let logs = collect_drill_logs(&drill_params(
            &fake, &loc, &job_refs, &cached, future, &cancel,
        ));
        assert_eq!(logs.log_entries.len(), CI_DETAIL_MAX_LOG_JOBS);
        assert_eq!(
            logs.log_summary.as_deref(),
            Some(
                "\u{2500}\u{2500} served logs for 16 of 18 failed jobs (job limit) \u{2500}\u{2500}"
            )
        );
    }

    #[test]
    fn ci_detail_cancel_stops_before_next_job() {
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fake = DrillFakeCi {
            cancel_on_logs: Some(std::sync::Arc::clone(&cancel)),
            ..DrillFakeCi::new()
        };
        let loc = thegn_core::remote::GitLoc::Local("/wt-drill".into());
        let (a, b) = (drill_job("a"), drill_job("b"));
        let jobs = [&a, &b];
        let future = std::time::Instant::now() + CI_DETAIL_WALL;
        let logs = collect_drill_logs(&drill_params(
            &fake, &loc, &jobs, &no_cache, future, &cancel,
        ));
        assert_eq!(
            fake.calls(),
            1,
            "cancel during the first fetch stops the second"
        );
        assert!(logs.cancelled);
    }

    /// Clears `CI_DETAIL_FLIGHT` on drop so a failing assertion cannot leak
    /// tokens into other tests sharing the static.
    struct CiDetailFlightReset;

    impl Drop for CiDetailFlightReset {
        fn drop(&mut self) {
            let mut coordinator = CI_DETAIL_FLIGHT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            coordinator.flight.clear();
            coordinator.queued = None;
        }
    }

    #[test]
    fn quit_signal_cancels_the_ci_detail_flight() {
        let _reset = CiDetailFlightReset;
        let running = ci_detail_token("/wt-quit-cancel", "run-running");
        let queued = ci_detail_token("/wt-quit-cancel", "run-queued");
        let running_cancel = std::sync::Arc::clone(&running.cancel);
        let queued_cancel = std::sync::Arc::clone(&queued.cancel);
        {
            let mut coordinator = CI_DETAIL_FLIGHT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            coordinator.flight.running = Some(running);
            coordinator.flight.queued = Some(queued);
        }
        cancel_ci_detail_for_shutdown();
        assert!(running_cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(queued_cancel.load(std::sync::atomic::Ordering::Relaxed));
        let coordinator = CI_DETAIL_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(coordinator.queued.is_none());
        assert!(coordinator.flight.queued.is_none());
    }
}
