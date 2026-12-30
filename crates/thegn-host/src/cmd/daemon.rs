//! `thegn daemon start|status|restart|stop` — control the pane daemon of this
//! state directory. `stop` covers every verified daemon known to it. The daemon
//! itself is run by the hidden bare `thegn daemon` (spawned by `start`, by
//! `thegn agent run`, or lazily by the first attach).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, anyhow};
use clap::Subcommand;
use thegn_core::config::Config;
use thegn_core::outln;
use thegn_core::store::{ControlStore, DaemonRow};
use thegn_svc::control::client::{ControlAddr, ControlClient};

#[derive(Debug, Default, PartialEq)]
struct Classified {
    ours: Vec<PathBuf>,
    unknown: Vec<PathBuf>,
    foreign: Vec<(PathBuf, String)>,
    unverified: Vec<(PathBuf, String)>,
}

#[derive(Subcommand, Clone)]
pub enum DaemonAction {
    /// Start the pane daemon in the background, unless one is already running.
    Start,
    /// Show the running daemon's pid, version, uptime, sessions and last
    /// recorded exit. Exits 1 when none is running.
    Status,
    /// Stop the pane daemon and start it again (admin). Ends every session it
    /// hosts, so it asks first when any are live.
    Restart {
        /// Do not ask before ending live sessions.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Stop every verified pane daemon for this state directory (admin).
    Stop,
}

pub fn run(cfg: &Config, action: DaemonAction) -> Result<()> {
    match action {
        DaemonAction::Start => start(cfg),
        DaemonAction::Status => status(cfg),
        DaemonAction::Restart { yes } => restart(cfg, yes),
        DaemonAction::Stop => stop(cfg),
    }
}

pub fn run_or_serve(
    cfg: &Config,
    socket: Option<PathBuf>,
    action: Option<DaemonAction>,
) -> Result<()> {
    match action {
        // A daemon verb drives the control socket; bare
        // `thegn daemon [--socket]` runs the daemon.
        Some(action) => run(cfg, action),
        None => crate::daemon::run_blocking(cfg, socket),
    }
}

fn stop_targets(
    registry: Vec<PathBuf>,
    configured: PathBuf,
    legacy_live: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut targets = Vec::with_capacity(registry.len() + 2);
    for path in registry.into_iter().chain([configured]).chain(legacy_live) {
        if seen.insert(path.clone()) {
            targets.push(path);
        }
    }
    targets
}

async fn wait_until_stopped<F, Fut>(
    targets: Vec<PathBuf>,
    deadline: Duration,
    mut probe: F,
) -> Vec<PathBuf>
where
    F: FnMut(PathBuf) -> Fut,
    Fut: Future<Output = bool>,
{
    let until = tokio::time::Instant::now() + deadline;
    let mut remaining = targets;
    loop {
        let mut still_live = Vec::with_capacity(remaining.len());
        let mut iter = remaining.into_iter();
        while let Some(target) = iter.next() {
            let now = tokio::time::Instant::now();
            if now >= until {
                still_live.push(target);
                still_live.extend(iter);
                return still_live;
            }
            let time_left = until - now;
            match tokio::time::timeout(time_left, probe(target.clone())).await {
                Ok(true) | Err(_) => still_live.push(target),
                Ok(false) => {}
            }
        }
        if still_live.is_empty() {
            return still_live;
        }
        let now = tokio::time::Instant::now();
        if now >= until {
            return still_live;
        }
        remaining = still_live;
        tokio::time::sleep((until - now).min(Duration::from_millis(100))).await;
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ShutdownResult {
    Stopped,
    Refused(String),
    StillRunning,
}

/// Ask every verified listener to shut down, then wait (under the ONE `deadline`) for each to disappear.
/// Results come back in `ours` order, one per listener.
async fn shutdown_ours<R, RF, P, PF>(
    ours: &[PathBuf],
    deadline: tokio::time::Instant,
    mut request: R,
    probe: P,
) -> Vec<(PathBuf, ShutdownResult)>
where
    R: FnMut(PathBuf) -> RF,
    RF: Future<Output = std::result::Result<(), String>>,
    P: FnMut(PathBuf) -> PF,
    PF: Future<Output = bool>,
{
    let mut refused = HashMap::new();
    let mut waiting = Vec::new();
    for path in ours {
        match probe_before_deadline(deadline, request(path.clone())).await {
            Some(Ok(())) => waiting.push(path.clone()),
            Some(Err(error)) => {
                refused.insert(path.clone(), error);
            }
            None => {
                refused.insert(
                    path.clone(),
                    "stop deadline reached before shutdown".to_string(),
                );
            }
        }
    }
    let survivors = wait_until_stopped(
        waiting,
        deadline.saturating_duration_since(tokio::time::Instant::now()),
        probe,
    )
    .await
    .into_iter()
    .collect::<HashSet<_>>();
    ours.iter()
        .map(|path| {
            let result = if let Some(error) = refused.remove(path) {
                ShutdownResult::Refused(error)
            } else if survivors.contains(path) {
                ShutdownResult::StillRunning
            } else {
                ShutdownResult::Stopped
            };
            (path.clone(), result)
        })
        .collect()
}

/// The failure labels `stop_verdict` reports: a refused listener as `"<label> (<error>)"`, a survivor as `"<label>"`.
fn shutdown_failures(
    results: &[(PathBuf, ShutdownResult)],
    label: impl Fn(&std::path::Path) -> String,
) -> Vec<String> {
    results
        .iter()
        .filter_map(|(path, result)| match result {
            ShutdownResult::Stopped => None,
            ShutdownResult::Refused(error) => Some(format!(
                "{} ({})",
                single_line(&label(path)),
                single_line(error)
            )),
            ShutdownResult::StillRunning => Some(single_line(&label(path))),
        })
        .collect()
}

async fn classify_targets<F, Fut>(
    targets: Vec<PathBuf>,
    deadline: tokio::time::Instant,
    mut probe: F,
) -> Classified
where
    F: FnMut(PathBuf) -> Fut,
    Fut: Future<Output = crate::daemon::client::StopProbe>,
{
    let mut classified = Classified::default();
    let mut targets = targets.into_iter();
    while let Some(target) = targets.next() {
        if tokio::time::Instant::now() >= deadline {
            classified.unknown.push(target);
            classified.unknown.extend(targets);
            break;
        }
        match tokio::time::timeout_at(deadline, probe(target.clone())).await {
            Ok(crate::daemon::client::StopProbe::NotRunning) => {}
            Ok(crate::daemon::client::StopProbe::Ours) => classified.ours.push(target),
            Ok(crate::daemon::client::StopProbe::Foreign(scope)) => {
                classified.foreign.push((target, scope));
            }
            Ok(crate::daemon::client::StopProbe::Unverified(reason)) => {
                classified.unverified.push((target, reason));
            }
            Err(_) => {
                classified.unknown.push(target);
                classified.unknown.extend(targets);
                break;
            }
        }
    }
    classified
}

fn stop_verdict(ours_total: usize, failures: &[String], unknown: &[String]) -> Result<()> {
    if failures.is_empty() && unknown.is_empty() {
        return Ok(());
    }
    let mut details = Vec::new();
    if !failures.is_empty() {
        let failures: Vec<String> = failures
            .iter()
            .map(|failure| single_line(failure))
            .collect();
        details.push(format!(
            "{} of {} listeners still live ({})",
            failures.len(),
            ours_total,
            failures.join(", ")
        ));
    }
    if !unknown.is_empty() {
        let unknown: Vec<String> = unknown.iter().map(|label| single_line(label)).collect();
        details.push(format!(
            "{} not confirmed ({})",
            unknown.len(),
            unknown.join(", ")
        ));
    }
    Err(anyhow!(
        "pane daemon stop incomplete: {}",
        details.join("; ")
    ))
}

/// Open the state DB to find daemons. When an older daemon blocks migration (the
/// upgrade case this verb exists to fix), read the registry without migrating.
fn open_for_discovery() -> Result<thegn_core::db::Db> {
    open_for_discovery_with(thegn_core::db::Db::open, || {
        thegn_core::db::Db::open_read_only_wal_at(&thegn_core::db::state_db_path())
    })
}

fn open_for_discovery_with(
    open: impl FnOnce() -> Result<thegn_core::db::Db>,
    open_read_only: impl FnOnce() -> Result<Option<thegn_core::db::Db>>,
) -> Result<thegn_core::db::Db> {
    match open() {
        Ok(db) => Ok(db),
        Err(error) if crate::stale_daemon::detect(&error).is_some() => {
            open_read_only()?.ok_or(error)
        }
        Err(error) => Err(error),
    }
}

/// What discovery found: the verified daemons of this state directory, and a
/// label for everything that could not be checked.
struct Found {
    ours: Vec<PathBuf>,
    unknown: Vec<String>,
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

fn total_deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + crate::daemon::service::SHUTDOWN_TOTAL_DEADLINE
}

fn stop(cfg: &Config) -> Result<()> {
    let rt = runtime()?;
    let deadline = total_deadline();
    let found = discover(&rt, cfg, deadline);
    if found.ours.is_empty() && found.unknown.is_empty() {
        outln!("no thegn pane daemon is running");
        return Ok(());
    }
    shutdown(&rt, found, deadline)
}

fn start(cfg: &Config) -> Result<()> {
    runtime()?.block_on(async {
        let running = crate::daemon::client::connect_daemon(&cfg.daemon)
            .await
            .is_some();
        let client = super::session::start_daemon(cfg).await?;
        let label = crate::daemon::client::socket_label(&client);
        let prefix = if running {
            "already running"
        } else {
            "started"
        };
        outln!("{}", status_line(prefix, &label));
        Ok(())
    })
}

fn status(cfg: &Config) -> Result<()> {
    let rt = runtime()?;
    let found = discover(&rt, cfg, total_deadline());
    // The registry only adds detail; a daemon that answers is reported anyway.
    let rows = registry_rows();
    let last_exit = match &rows {
        Ok(rows) => last_exit_line(rows, crate::platform::pid_alive),
        Err(_) => "unknown (the daemon registry could not be read)".to_string(),
    };
    let rows = rows.unwrap_or_default();
    for path in &found.ours {
        let live = rt.block_on(live_sessions(std::slice::from_ref(path)));
        let row = live_row(&rows, path, crate::platform::pid_alive);
        for line in status_lines(path, row, live, &last_exit, crate::daemon::now_ms()) {
            outln!("{line}");
        }
    }
    if !found.ours.is_empty() {
        return Ok(());
    }
    if !found.unknown.is_empty() {
        return Err(crate::public_refusal(
            "could not tell whether a pane daemon is running; what could not be checked is listed above",
        ));
    }
    outln!("last exit: {last_exit}");
    Err(crate::daemon::client::no_daemon_error())
}

fn restart(cfg: &Config, yes: bool) -> Result<()> {
    if crate::daemon::hosted_control_socket(
        std::env::var("THEGN_SESSION_ID").ok().as_deref(),
        std::env::var("THEGN_CONTROL_SOCKET").ok().as_deref(),
    )
    .is_some()
    {
        // Stopping the daemon ends this very session before the start could run.
        return Err(crate::public_refusal(
            "this terminal is hosted by the pane daemon and would end with it; run `thegn daemon restart` from a terminal outside thegn",
        ));
    }
    let rt = runtime()?;
    let found = discover(&rt, cfg, total_deadline());
    if !found.unknown.is_empty() {
        return Err(crate::public_refusal(
            "nothing was restarted: what is listed above could not be checked, and a new daemon will not start beside it",
        ));
    }
    if !found.ours.is_empty() {
        if serves_clients(&registry_rows()?, &found.ours) {
            return Err(crate::public_refusal(
                "the running daemon was started by `thegn serve`; restart that command instead, or its remote listener would be lost",
            ));
        }
        let live = rt.block_on(live_sessions(&found.ours));
        if !yes && let Some(prompt) = restart_prompt(live) {
            super::wt::require_rm_confirmation_tty(
                std::io::IsTerminal::is_terminal(&std::io::stdin()),
                &prompt,
            )?;
            if !super::confirm(&prompt) {
                outln!("aborted");
                return Ok(());
            }
        }
        shutdown(&rt, found, total_deadline())?;
    }
    drop(rt);
    start(cfg)
}

/// The question to ask before ending `live` sessions; `None` when there are
/// none. A roster that could not be read (`live` is `None`) is asked about too.
fn restart_prompt(live: Option<usize>) -> Option<String> {
    match live {
        Some(0) => None,
        Some(count) => Some(format!(
            "restarting the pane daemon ends {count} live session(s). Continue?"
        )),
        None => Some(
            "restarting the pane daemon ends every session it hosts (they could not be counted). Continue?"
                .to_string(),
        ),
    }
}

/// Live sessions across `daemons`, or `None` when any roster is unavailable.
async fn live_sessions(daemons: &[PathBuf]) -> Option<usize> {
    let mut live = 0;
    for path in daemons {
        let client = ControlClient::new(ControlAddr::Unix(path.clone()));
        let sessions = client.sessions().await.ok()?;
        live += sessions
            .iter()
            .filter(|session| session.exited_at_ms.is_none())
            .count();
    }
    Some(live)
}

/// Newest registry rows to read per scope.
const REGISTRY_ROWS: usize = 32;

fn registry_rows() -> Result<Vec<DaemonRow>> {
    let db = open_for_discovery()?;
    let mut rows = Vec::new();
    for scope in crate::daemon::scope_aliases() {
        rows.extend(db.daemons_in_scope_newest(&scope, REGISTRY_ROWS)?);
    }
    Ok(rows)
}

/// The registry row of the live daemon at `path`.
fn live_row<'a>(
    rows: &'a [DaemonRow],
    path: &std::path::Path,
    pid_alive: impl Fn(i64) -> bool,
) -> Option<&'a DaemonRow> {
    let endpoint = thegn_svc::ipc::IpcEndpoint::for_socket_path(path).display();
    rows.iter()
        .find(|row| row.endpoint == endpoint && pid_alive(row.pid))
}

/// Whether any of `daemons` is a `thegn serve`, which registers a TCP address.
fn serves_clients(rows: &[DaemonRow], daemons: &[PathBuf]) -> bool {
    daemons.iter().any(|path| {
        live_row(rows, path, crate::platform::pid_alive).is_some_and(|row| row.tcp_addr.is_some())
    })
}

/// The last exit the registry can prove. A clean exit deletes its row, so a row
/// whose process is gone is a daemon that died without cleaning up; the next
/// daemon to start sweeps it.
fn last_exit_line(rows: &[DaemonRow], pid_alive: impl Fn(i64) -> bool) -> String {
    match rows
        .iter()
        .filter(|row| !pid_alive(row.pid))
        .max_by_key(|row| row.heartbeat_at)
    {
        Some(row) => format!(
            "pid {} died without a clean shutdown (last heartbeat {} ago)",
            row.pid,
            thegn_core::usage::fmt_age_ago(row.heartbeat_at / 1000, crate::daemon::now_ms() / 1000)
        ),
        None => "no unclean exit recorded".to_string(),
    }
}

fn status_lines(
    path: &std::path::Path,
    row: Option<&DaemonRow>,
    live: Option<usize>,
    last_exit: &str,
    now_ms: i64,
) -> Vec<String> {
    let unknown = || "unknown".to_string();
    let version = row.map_or_else(unknown, |row| {
        single_line(
            row.version
                .strip_suffix(crate::daemon::SESSION_MIGRATION_FENCE_VERSION_SUFFIX)
                .unwrap_or(&row.version),
        )
    });
    let uptime = row.map_or_else(unknown, |row| {
        let secs = now_ms.saturating_sub(row.started_at) / 1000;
        crate::detail::status_modal::fmt_uptime(u64::try_from(secs).unwrap_or(0))
    });
    let pid = row.map_or_else(unknown, |row| row.pid.to_string());
    let sessions = live.map_or_else(unknown, |live| format!("{live} live"));
    vec![
        status_line("running", &path.display().to_string()),
        format!("  pid:       {pid}"),
        format!("  version:   {version}"),
        format!("  uptime:    {uptime}"),
        format!("  sessions:  {sessions}"),
        format!("  last exit: {last_exit}"),
    ]
}

/// Find and verify this state directory's daemons, printing one line for each
/// endpoint that is foreign or could not be checked.
fn discover(
    rt: &tokio::runtime::Runtime,
    cfg: &Config,
    stop_deadline: tokio::time::Instant,
) -> Found {
    rt.block_on(async {
        let scopes = crate::daemon::scope_aliases();
        let registry = match probe_before_deadline(
            stop_deadline,
            tokio::task::spawn_blocking({
                let scopes = scopes.clone();
                move || -> Result<Vec<PathBuf>> {
                    let db = open_for_discovery()?;
                    Ok(scopes
                        .iter()
                        .filter_map(|scope| {
                            thegn_svc::control::client::discover(
                                &db,
                                scope,
                                crate::daemon::now_ms(),
                            )
                        })
                        .filter_map(|addr| match addr {
                            ControlAddr::Unix(path) => Some(path),
                            ControlAddr::Tcp { .. } | ControlAddr::HttpOrigin { .. } => None,
                            #[cfg(feature = "iroh")]
                            ControlAddr::Iroh { .. } => None,
                        })
                        .collect::<Vec<_>>())
                }
            }),
        )
        .await
        {
            Some(Ok(Ok(paths))) => (paths, None),
            Some(Ok(Err(error))) => (Vec::new(), Some(Some(error.to_string()))),
            Some(Err(error)) => (Vec::new(), Some(Some(error.to_string()))),
            None => (Vec::new(), Some(None)),
        };
        let (registry, registry_error) = registry;
        let mut unknown = Vec::new();
        match registry_error {
            Some(Some(error)) => {
                outln!(
                    "unknown: listener registry could not be read ({})",
                    single_line(&error)
                );
                unknown.push("listener registry".to_string());
            }
            Some(None) => {
                outln!("unknown: listener registry not read before the deadline");
                unknown.push("listener registry".to_string());
            }
            None => {}
        }
        let configured = crate::daemon::socket_path(&cfg.daemon);
        let legacy_path = thegn_core::config_daemon::legacy_socket_path(
            &thegn_core::util::xdg_state_home().join("thegn"),
        );
        let legacy = (crate::daemon::legacy_socket_state()
            == crate::daemon::LegacySocketState::Live)
            .then_some(legacy_path);
        let targets = stop_targets(registry, configured, legacy);

        let classified = classify_targets(targets, stop_deadline, {
            let scopes = scopes.clone();
            move |path| {
                let scopes = scopes.clone();
                async move {
                    let client = ControlClient::new(ControlAddr::Unix(path));
                    crate::daemon::client::probe_stop_target(&client, &scopes).await
                }
            }
        })
        .await;
        let ours = classified.ours;
        for (path, reason) in classified.unverified {
            let client = ControlClient::new(ControlAddr::Unix(path.clone()));
            let label = single_line(&crate::daemon::client::socket_label(&client));
            outln!("{}", peer_line("unverified", &label, &reason));
            unknown.push(label);
        }
        for (path, scope) in classified.foreign {
            let client = ControlClient::new(ControlAddr::Unix(path));
            outln!(
                "{}",
                peer_line(
                    "skipped",
                    &crate::daemon::client::socket_label(&client),
                    &format!("belongs to a different state directory (scope {scope})"),
                )
            );
        }
        for path in classified.unknown {
            let client = ControlClient::new(ControlAddr::Unix(path));
            let label = single_line(&crate::daemon::client::socket_label(&client));
            outln!(
                "{}",
                peer_line("unknown", &label, "deadline reached before it was checked")
            );
            unknown.push(label);
        }
        Found { ours, unknown }
    })
}

/// Shut down every verified daemon in `found` and report each one.
fn shutdown(
    rt: &tokio::runtime::Runtime,
    found: Found,
    stop_deadline: tokio::time::Instant,
) -> Result<()> {
    let Found { ours, unknown } = found;
    rt.block_on(async {
        let results = shutdown_ours(
            &ours,
            stop_deadline,
            |path| async move {
                shutdown_request_outcome(
                    ControlClient::new(ControlAddr::Unix(path))
                        .call_raw("POST", "/v1/daemon/shutdown", None)
                        .await,
                )
            },
            |path| async move {
                let health = ControlClient::new(ControlAddr::Unix(path)).health().await;
                still_live(&health)
            },
        )
        .await;
        for (path, result) in &results {
            let client = ControlClient::new(ControlAddr::Unix(path.clone()));
            let label = single_line(&crate::daemon::client::socket_label(&client));
            match result {
                ShutdownResult::Refused(error) => {
                    outln!("{}", peer_line("shutdown refused for", &label, error));
                }
                ShutdownResult::StillRunning => {
                    outln!(
                        "{}",
                        status_line(
                            &format!(
                                "still running after {}s:",
                                crate::daemon::service::SHUTDOWN_TOTAL_DEADLINE.as_secs()
                            ),
                            &label
                        )
                    );
                }
                ShutdownResult::Stopped => outln!("{}", status_line("stopped", &label)),
            }
        }
        let failures = shutdown_failures(&results, |path| {
            let client = ControlClient::new(ControlAddr::Unix(path.to_path_buf()));
            crate::daemon::client::socket_label(&client)
        });
        stop_verdict(ours.len(), &failures, &unknown)
    })
}

/// Neutralize terminal controls and line breaks so one untrusted value cannot
/// forge an extra status or diagnostic line.
fn single_line(text: &str) -> String {
    thegn_core::terminal_text::display_text(text).into_owned()
}

/// One `<verb> <label>: <detail>` status line. The detail (an error reply or a reported scope) comes from whatever
/// answers at the socket, which is not yet a verified thegn daemon, so terminal controls and line breaks in it are
/// neutralized before it reaches stdout.
fn peer_line(verb: &str, label: &str, detail: &str) -> String {
    format!("{verb} {}: {}", single_line(label), single_line(detail))
}

/// One ordinary `<prefix> <label>` status line (stopped or still running).
fn status_line(prefix: &str, label: &str) -> String {
    format!("{prefix} {}", single_line(label))
}

/// What one shutdown request means for its listener. A request that proves
/// nothing is listening any more (the daemon exited between classification and
/// this request, e.g. a second `daemon stop` racing this one) is not a
/// refusal: the listener goes on to the wait, whose health probe confirms it
/// is gone.
fn shutdown_request_outcome<T>(reply: anyhow::Result<T>) -> std::result::Result<(), String> {
    match reply {
        Ok(_) => Ok(()),
        Err(error) if crate::daemon::client::proves_no_listener(&error) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn still_live(health: &anyhow::Result<()>) -> bool {
    match health {
        Ok(()) => true,
        Err(error) => !crate::daemon::client::proves_no_listener(error),
    }
}

async fn probe_before_deadline<F: Future>(
    deadline: tokio::time::Instant,
    future: F,
) -> Option<F::Output> {
    tokio::time::timeout_at(deadline, future).await.ok()
}

#[cfg(test)]
mod tests {
    use super::{
        Classified, ShutdownResult, classify_targets, last_exit_line, live_row, peer_line,
        probe_before_deadline, restart_prompt, shutdown_failures, shutdown_ours,
        shutdown_request_outcome, single_line, status_line, status_lines, still_live, stop_targets,
        stop_verdict, wait_until_stopped,
    };
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use thegn_core::config::{Config, DaemonConfig};

    fn row(pid: i64, endpoint: &str, heartbeat_at: i64) -> thegn_core::store::DaemonRow {
        thegn_core::store::DaemonRow {
            daemon_id: format!("d{pid}"),
            pid,
            scope: "scope".into(),
            endpoint: endpoint.into(),
            tcp_addr: None,
            control_origin: None,
            hostname: "example-host".into(),
            version: format!(
                "1.2.3{}",
                crate::daemon::SESSION_MIGRATION_FENCE_VERSION_SUFFIX
            ),
            started_at: 1_000,
            heartbeat_at,
        }
    }

    #[test]
    fn restart_asks_only_when_sessions_would_or_might_end() {
        assert_eq!(restart_prompt(Some(0)), None);
        assert!(restart_prompt(Some(2)).unwrap().contains("2 live session"));
        assert!(restart_prompt(None).unwrap().contains("every session"));
    }

    #[test]
    fn status_reports_the_live_row_and_the_last_unclean_exit() {
        let path = PathBuf::from("/run/thegn/d.sock");
        let endpoint = thegn_svc::ipc::IpcEndpoint::for_socket_path(&path).display();
        // The dead row is newer: it must not be mistaken for the live daemon.
        let rows = [row(7, &endpoint, 9_000), row(8, &endpoint, 5_000)];
        let alive = |pid: i64| pid == 8;
        let last_exit = last_exit_line(&rows, alive);
        assert!(last_exit.starts_with("pid 7 died"), "{last_exit}");
        assert_eq!(
            last_exit_line(&rows[1..], alive),
            "no unclean exit recorded"
        );

        let found = live_row(&rows, &path, alive);
        let text = status_lines(&path, found, Some(3), &last_exit, 62_000).join("\n");
        for part in [
            "running /run/thegn/d.sock",
            "pid:       8",
            "version:   1.2.3\n",
            "uptime:    1m 1s",
            "sessions:  3 live",
            "last exit: pid 7",
        ] {
            assert!(text.contains(part), "{part:?} missing from {text}");
        }
        let bare = status_lines(&path, None, None, "none", 0).join("\n");
        assert!(bare.contains("pid:       unknown") && bare.contains("sessions:  unknown"));
    }

    #[test]
    fn stop_status_lines_neutralize_text_reported_by_the_listener() {
        // A listener that is not a verified daemon chooses its error text and its reported scope.
        let hostile = "x\nstopped /run/user/1000/thegn/daemon.sock\u{1b}[2J\u{202e}";
        for line in [
            peer_line("unverified", "/tmp/d.sock", hostile),
            peer_line("shutdown refused for", "/tmp/d.sock", hostile),
            peer_line(
                "skipped",
                "/tmp/d.sock",
                &format!("belongs to a different state directory (scope {hostile})"),
            ),
            peer_line("unverified", hostile, "scope probe timed out"),
        ] {
            assert_eq!(line.lines().count(), 1, "{line:?}");
            assert!(
                !line
                    .chars()
                    .any(thegn_core::terminal_text::is_terminal_sensitive),
                "{line:?}"
            );
        }
        assert_eq!(
            peer_line("unverified", "/tmp/d.sock", "scope probe timed out"),
            "unverified /tmp/d.sock: scope probe timed out"
        );
    }

    #[test]
    fn stop_status_and_verdict_neutralize_hostile_labels_and_refusals() {
        let hostile_path = "/run/daemon\nstopped /self\u{1b}[2J\u{202e}";
        let hostile_error = "refused\nstopped /run/user/1000/thegn/daemon.sock\u{1b}[2J";
        for line in [
            status_line("stopped", hostile_path),
            status_line("still running after 5s:", hostile_path),
            peer_line(
                "unknown",
                hostile_path,
                "stop deadline reached before it was checked",
            ),
        ] {
            assert_eq!(line.lines().count(), 1, "{line:?}");
            assert!(
                !line
                    .chars()
                    .any(thegn_core::terminal_text::is_terminal_sensitive),
                "{line:?}"
            );
        }
        assert_eq!(single_line("ok"), "ok");

        let results = vec![
            (
                PathBuf::from(hostile_path),
                ShutdownResult::Refused(hostile_error.to_string()),
            ),
            (PathBuf::from("legacy"), ShutdownResult::StillRunning),
        ];
        let failures = shutdown_failures(&results, |path| path.display().to_string());
        assert_eq!(failures.len(), 2);
        for failure in &failures {
            assert_eq!(failure.lines().count(), 1, "{failure:?}");
            assert!(
                !failure
                    .chars()
                    .any(thegn_core::terminal_text::is_terminal_sensitive),
                "{failure:?}"
            );
        }
        let error = stop_verdict(3, &failures, &[hostile_path.to_string()])
            .expect_err("failures and unknown listeners fail the stop");
        let message = error.to_string();
        assert_eq!(message.lines().count(), 1, "{message:?}");
        assert!(
            !message
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive),
            "{message:?}"
        );
    }

    #[test]
    fn stop_discovery_falls_back_to_read_only_when_schema_migration_is_blocked() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = dir.path().join("thegn.db");
        let socket = dir.path().join("daemon.sock");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE daemons (
                daemon_id TEXT PRIMARY KEY, pid INTEGER NOT NULL, scope TEXT NOT NULL,
                endpoint TEXT NOT NULL, tcp_addr TEXT, control_origin TEXT,
                hostname TEXT NOT NULL, version TEXT NOT NULL, started_at INTEGER NOT NULL,
                heartbeat_at INTEGER NOT NULL
             );
             CREATE INDEX idx_daemons_scope_heartbeat ON daemons(scope, heartbeat_at);
             INSERT INTO daemons VALUES ('old', 1234, '/state', '{}', NULL, NULL,
                                        'host', 'old', 1, 1000);
             PRAGMA user_version = {};",
            socket.display(),
            thegn_core::db::SCHEMA_VERSION - 1,
        ))
        .unwrap();
        drop(conn);

        let db = super::open_for_discovery_with(
            || {
                Err(thegn_core::db::MigrationAccessError::OldSchemaInUse {
                    database: path.clone(),
                }
                .into())
            },
            || thegn_core::db::Db::open_read_only_wal_at(&path),
        )
        .expect("the old-schema registry should remain readable");
        let discovered =
            thegn_svc::control::client::discover(&db, "/state", 1_000).expect("daemon socket");
        drop(db);
        match discovered {
            thegn_svc::control::client::ControlAddr::Unix(path) => assert_eq!(path, socket),
            _ => panic!("expected a local unix socket"),
        }
    }

    #[test]
    fn stop_reports_an_unverified_listener_as_unknown_and_fails() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let _state = crate::testenv::IsolatedState::new();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("daemon.sock");
        let endpoint = thegn_svc::ipc::IpcEndpoint::for_socket_path(&socket);
        let listener = rt.block_on(async {
            match thegn_svc::ipc::IpcListener::bind_exclusive(&endpoint)
                .await
                .unwrap()
            {
                thegn_svc::ipc::BindOutcome::Bound(listener) => listener,
                thegn_svc::ipc::BindOutcome::AlreadyRunning => panic!("fresh socket must bind"),
            }
        });
        let accept_task = rt.spawn(async move {
            let mut listener = listener;
            while let Ok(stream) = listener.accept_stream().await {
                drop(stream);
            }
        });
        let config = Config {
            daemon: DaemonConfig {
                socket: socket.display().to_string(),
                ..Default::default()
            },
            ..Default::default()
        };

        // stop() builds its own runtime, so run it on a plain thread outside this one.
        let result = std::thread::spawn(move || super::stop(&config))
            .join()
            .unwrap();

        rt.block_on(async {
            accept_task.abort();
            assert!(accept_task.await.is_err());
        });
        let error = result.expect_err("an unverified listener must fail daemon stop");
        assert!(
            error.to_string().contains(&socket.display().to_string()),
            "the failure must name the unverified socket: {error}"
        );
        assert!(
            error.to_string().contains("not confirmed"),
            "unverified listeners must be included in the unknown stop verdict: {error}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn classify_targets_reports_a_probe_that_outlasts_the_deadline_as_unknown() {
        let a = PathBuf::from("a");
        let b = PathBuf::from("b");
        let c = PathBuf::from("c");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let classified = classify_targets(
            vec![a, b.clone(), c.clone()],
            deadline,
            move |path| async move {
                if path == *"a" {
                    crate::daemon::client::StopProbe::NotRunning
                } else {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    crate::daemon::client::StopProbe::Ours
                }
            },
        )
        .await;
        assert!(classified.ours.is_empty());
        assert_eq!(classified.unknown, vec![b, c]);
        assert_eq!(tokio::time::Instant::now(), deadline);
    }

    #[tokio::test(start_paused = true)]
    async fn classify_targets_keeps_an_unverified_listener_out_of_not_running() {
        let classified = classify_targets(
            vec![PathBuf::from("a")],
            tokio::time::Instant::now() + Duration::from_secs(1),
            |_path| async { crate::daemon::client::StopProbe::Unverified("500".into()) },
        )
        .await;
        assert_eq!(
            classified.unverified,
            vec![(PathBuf::from("a"), "500".to_string())]
        );
        assert!(classified.ours.is_empty());
        assert!(classified.unknown.is_empty());
        let verdict = stop_verdict(0, &[], &["a".into()]);
        assert!(verdict.is_err());
        assert!(verdict.unwrap_err().to_string().contains("a"));
    }

    #[test]
    fn a_health_error_that_does_not_prove_absence_keeps_the_target_live() {
        let healthy: anyhow::Result<()> = Ok(());
        let timeout = Err(anyhow::Error::new(
            thegn_svc::control::client::ControlBoundError::RequestTimeout,
        ));
        let refused = Err(anyhow::Error::new(std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused,
        )));

        assert!(still_live(&healthy));
        assert!(still_live(&timeout));
        assert!(!still_live(&refused));
    }

    #[tokio::test(start_paused = true)]
    async fn a_listener_that_vanished_before_its_shutdown_request_counts_as_stopped() {
        let gone = PathBuf::from("gone");
        let refusing = PathBuf::from("refusing");
        let ours = vec![gone.clone(), refusing.clone()];
        let results = shutdown_ours(
            &ours,
            tokio::time::Instant::now() + Duration::from_secs(3),
            |path| async move {
                shutdown_request_outcome::<()>(Err(if path.as_os_str() == "gone" {
                    anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
                        .context("connect to the pane daemon")
                } else {
                    anyhow::Error::new(
                        thegn_svc::control::client::ControlBoundError::RequestTimeout,
                    )
                }))
            },
            |path| async move {
                let health: anyhow::Result<()> = Err(anyhow::Error::new(std::io::Error::from(
                    if path.as_os_str() == "gone" {
                        std::io::ErrorKind::ConnectionRefused
                    } else {
                        std::io::ErrorKind::TimedOut
                    },
                )));
                still_live(&health)
            },
        )
        .await;

        assert_eq!(results[0], (gone, ShutdownResult::Stopped));
        assert!(
            matches!(&results[1], (path, ShutdownResult::Refused(_)) if *path == refusing),
            "a request that failed against a present listener stays a refusal: {results:?}"
        );
        assert_eq!(shutdown_request_outcome(Ok(())), Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn classify_targets_keeps_ours_and_foreign_before_the_deadline() {
        let ours = PathBuf::from("ours");
        let foreign = PathBuf::from("foreign");
        let classified = classify_targets(
            vec![ours.clone(), foreign.clone()],
            tokio::time::Instant::now() + Duration::from_secs(1),
            move |path| async move {
                if path == *"ours" {
                    crate::daemon::client::StopProbe::Ours
                } else {
                    crate::daemon::client::StopProbe::Foreign("other".into())
                }
            },
        )
        .await;
        assert_eq!(
            classified,
            Classified {
                ours: vec![ours],
                unknown: Vec::new(),
                foreign: vec![(foreign, "other".into())],
                unverified: vec![],
            }
        );
    }

    #[test]
    fn stop_verdict_with_only_unknown_listeners_is_an_error() {
        let result = stop_verdict(0, &[], &["/run/x.sock".into()]);
        match result {
            Err(error) => assert!(error.to_string().contains("/run/x.sock")),
            Ok(()) => panic!("unknown listener must make stop fail"),
        }
        assert!(stop_verdict(0, &[], &[]).is_ok());
        let result = stop_verdict(
            2,
            &["/run/live-a.sock".into()],
            &["/run/unchecked-b.sock".into()],
        );
        match result {
            Err(error) => {
                let message = error.to_string();
                assert!(message.contains("/run/live-a.sock"));
                assert!(message.contains("/run/unchecked-b.sock"));
            }
            Ok(()) => panic!("live and unknown listeners must make stop fail"),
        }
    }

    #[test]
    fn stop_targets_collapse_duplicates_and_keep_precedence() {
        let a = PathBuf::from("a");
        let b = PathBuf::from("b");
        let c = PathBuf::from("c");
        assert_eq!(
            stop_targets(
                vec![a.clone(), b.clone(), a.clone()],
                b.clone(),
                Some(c.clone())
            ),
            vec![a, b, c]
        );
        assert_eq!(
            stop_targets(Vec::new(), PathBuf::from("a"), None),
            vec![PathBuf::from("a")]
        );
    }

    #[test]
    fn stop_targets_add_the_legacy_socket_only_when_live() {
        let configured = PathBuf::from("configured");
        let legacy = PathBuf::from("legacy");
        assert_eq!(
            stop_targets(Vec::new(), configured.clone(), None),
            vec![configured.clone()]
        );
        assert_eq!(
            stop_targets(Vec::new(), configured.clone(), Some(configured.clone())),
            vec![configured]
        );
        assert_eq!(
            stop_targets(
                Vec::new(),
                PathBuf::from("configured"),
                Some(legacy.clone())
            ),
            vec![PathBuf::from("configured"), legacy]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_until_stopped_returns_survivors_after_one_total_deadline() {
        let a = PathBuf::from("a");
        let b = PathBuf::from("b");
        let b_probe = b.clone();
        let polls = Arc::new(Mutex::new(HashMap::<PathBuf, usize>::new()));
        let started = tokio::time::Instant::now();
        let survivors = wait_until_stopped(vec![a.clone(), b.clone()], Duration::from_secs(3), {
            let polls = Arc::clone(&polls);
            move |path| {
                let polls = Arc::clone(&polls);
                let is_b = path == b_probe;
                async move {
                    let mut polls = polls
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let count = polls.entry(path.clone()).or_insert(0);
                    *count += 1;
                    is_b || *count <= 2
                }
            }
        })
        .await;
        let elapsed = tokio::time::Instant::now() - started;
        assert_eq!(survivors, vec![b]);
        assert!(elapsed >= Duration::from_secs(3));
        assert!(elapsed < Duration::from_secs(4));
    }

    #[tokio::test(start_paused = true)]
    async fn probe_before_deadline_shares_one_budget_across_probes() {
        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_secs(1);
        assert_eq!(
            probe_before_deadline(deadline, async {
                tokio::time::sleep(Duration::from_millis(800)).await;
                true
            })
            .await,
            Some(true)
        );
        assert_eq!(
            probe_before_deadline(deadline, async {
                tokio::time::sleep(Duration::from_millis(800)).await;
                true
            })
            .await,
            None
        );
        assert_eq!(tokio::time::Instant::now(), deadline);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_until_stopped_returns_immediately_when_all_stop() {
        let started = tokio::time::Instant::now();
        let survivors = wait_until_stopped(
            vec![PathBuf::from("a"), PathBuf::from("b")],
            Duration::from_secs(3),
            |_path| async { false },
        )
        .await;
        assert!(survivors.is_empty());
        assert!(tokio::time::Instant::now() - started < Duration::from_millis(200));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ours_reports_current_plus_two_legacy_listeners_individually() {
        let current = PathBuf::from("current");
        let legacy_a = PathBuf::from("legacy_a");
        let legacy_b = PathBuf::from("legacy_b");
        let ours = vec![current.clone(), legacy_a.clone(), legacy_b.clone()];
        let started = tokio::time::Instant::now();
        let results = shutdown_ours(
            &ours,
            started + Duration::from_secs(3),
            |path| async move {
                if path.as_os_str() == "legacy_a" {
                    Err("503 refused".to_string())
                } else {
                    Ok(())
                }
            },
            |path| async move { path.as_os_str() == "legacy_b" },
        )
        .await;

        assert_eq!(
            results,
            vec![
                (current, ShutdownResult::Stopped),
                (legacy_a, ShutdownResult::Refused("503 refused".to_string())),
                (legacy_b, ShutdownResult::StillRunning),
            ]
        );
        let failures = shutdown_failures(&results, |path| path.display().to_string());
        assert_eq!(
            failures,
            vec!["legacy_a (503 refused)".to_string(), "legacy_b".to_string()]
        );
        let error = stop_verdict(3, &failures, &[]).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("2 of 3 listeners still live"));
        assert!(message.contains("legacy_a"));
        assert!(message.contains("legacy_b"));
        let elapsed = tokio::time::Instant::now() - started;
        assert!(elapsed >= Duration::from_secs(3));
        assert!(elapsed < Duration::from_secs(4));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ours_with_every_listener_gone_has_no_failures() {
        let ours = vec![
            PathBuf::from("current"),
            PathBuf::from("legacy_a"),
            PathBuf::from("legacy_b"),
        ];
        let results = shutdown_ours(
            &ours,
            tokio::time::Instant::now() + Duration::from_secs(3),
            |_path| async { Ok(()) },
            |_path| async { false },
        )
        .await;

        assert!(
            results
                .iter()
                .all(|(_, result)| matches!(result, ShutdownResult::Stopped))
        );
        let failures = shutdown_failures(&results, |path| path.display().to_string());
        assert!(failures.is_empty());
        assert!(stop_verdict(3, &[], &[]).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_shutdown_request_spends_the_one_total_deadline_and_never_reports_success() {
        let a = PathBuf::from("a");
        let b = PathBuf::from("b");
        let ours = vec![a.clone(), b.clone()];
        let started = tokio::time::Instant::now();
        let results = shutdown_ours(
            &ours,
            started + Duration::from_secs(2),
            |path| async move {
                if path.as_os_str() == "a" {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                }
                Ok(())
            },
            |_path| async { true },
        )
        .await;

        assert_eq!(
            results[0],
            (
                a,
                ShutdownResult::Refused("stop deadline reached before shutdown".to_string())
            )
        );
        assert_eq!(results[1].1, ShutdownResult::StillRunning);
        assert_eq!(
            tokio::time::Instant::now() - started,
            Duration::from_secs(2)
        );
    }
}
