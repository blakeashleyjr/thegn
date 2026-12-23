//! `thegn machine0-ssh <name> [--] [cmd…]` — the self-bridge that gives a
//! machine0 env its CLI exec prefix (the role `vps-ssh`/`sprite-exec` play for
//! their providers): the interactive pane, chrome git/fs reads, and the persisted
//! worktree location all run through it, so the whole provider machinery reaches
//! the VM without a vendor CLI.
//!
//! machine0 is MCP-native (no ledger), so the VM's IP + ssh user are resolved via
//! the provider (`vm_get`). Two modes, keyed on whether we own a PTY:
//! - **interactive pane** (stdin is a tty) → `resolve_endpoint` (WAKES a
//!   suspended VM — resume-on-open) and attaches with `-tt`.
//! - **control read** (non-tty git/fs poll) → `peek_endpoint` (never wakes a
//!   parked VM; errors when suspended so the chrome serves cached state).
//!
//! A small on-disk `(ip,user)` cache keeps control reads off the MCP hot path.

use std::fs::{self, File, OpenOptions};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use thegn_core::config::{Config, RemoteTransport};
use thegn_svc::vps::{registry, ssh_shim};

/// Cached `(ip, user)` for a machine0 sandbox — avoids a `vm_get` per chrome
/// git-tick. Written on every resolve; cleared on suspend/destroy (see [`clear`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Endpoint {
    ip: String,
    user: String,
    #[serde(default)]
    updated_at_ns: u128,
}

fn cache_dir() -> PathBuf {
    thegn_core::util::thegn_dir().join("machine0")
}

fn cache_path(name: &str) -> PathBuf {
    cache_dir().join(format!("{name}.json"))
}

fn with_cache_lock<T>(f: impl FnOnce() -> T) -> Option<T> {
    fs::create_dir_all(cache_dir()).ok()?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(cache_dir().join(".lock"))
        .ok()?;
    let _guard = lock_cache_file(&lock).ok()?;
    let result = f();
    Some(result)
}

#[cfg(unix)]
struct CacheLockGuard<'a>(&'a File);

#[cfg(unix)]
fn lock_cache_file(file: &File) -> std::io::Result<CacheLockGuard<'_>> {
    use std::os::fd::AsRawFd;
    // SAFETY: `file` is an open descriptor and remains alive for the lock's
    // entire scope. The lock file is persistent, so processes share its inode.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
        Ok(CacheLockGuard(file))
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(unix)]
impl Drop for CacheLockGuard<'_> {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: this is the same still-open descriptor that acquired LOCK_EX.
        let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(windows)]
struct CacheLockGuard<'a> {
    file: &'a File,
    overlapped: windows_sys::Win32::System::IO::OVERLAPPED,
}

#[cfg(windows)]
fn lock_cache_file(file: &File) -> std::io::Result<CacheLockGuard<'_>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LockFileEx};
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let mut overlapped = OVERLAPPED::default();
    // SAFETY: the handle is open for this guard's lifetime, and `overlapped`
    // remains stored in the guard until the matching unlock.
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if locked != 0 {
        Ok(CacheLockGuard { file, overlapped })
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
impl Drop for CacheLockGuard<'_> {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        // SAFETY: this guard holds the open handle and matching OVERLAPPED that
        // acquired the exclusive byte-range lock.
        let _ = unsafe { UnlockFileEx(self.file.as_raw_handle(), 0, 1, 0, &mut self.overlapped) };
    }
}

#[cfg(not(any(unix, windows)))]
struct CacheLockGuard<'a> {
    _file: &'a File,
}

#[cfg(not(any(unix, windows)))]
fn lock_cache_file(file: &File) -> std::io::Result<CacheLockGuard<'_>> {
    Ok(CacheLockGuard { _file: file })
}

fn read_cache_unlocked(name: &str) -> Option<(String, String)> {
    let ep: Endpoint = serde_json::from_slice(&std::fs::read(cache_path(name)).ok()?).ok()?;
    // A malformed entry is a miss: it re-resolves instead of reaching ssh.
    checked_endpoint(&ep.ip, &ep.user)
        .is_ok()
        .then_some((ep.ip, ep.user))
}

/// Refuse an endpoint that is not plain address and login-name text. Both
/// halves come from outside this process (the machine0 API's `address` and
/// `defaultSSHUsername`, or the on-disk cache) and become the `user@ip`
/// argument of ssh/mosh, which follows the options with no `--`: a user such
/// as `-oProxyCommand=…` would be parsed as an ssh option and run locally.
/// The refusal names neither value, so remote text never reaches the pane.
fn checked_endpoint(ip: &str, user: &str) -> Result<()> {
    use thegn_core::config_validate::validate_ssh_host_setting;
    let host_ok = ip.parse::<std::net::IpAddr>().is_ok()
        || (!ip.contains('@') && validate_ssh_host_setting("address", ip).is_ok());
    let user_ok = !user.is_empty()
        && !user.contains('@')
        && validate_ssh_host_setting("user", &format!("{user}@localhost")).is_ok();
    if host_ok && user_ok {
        Ok(())
    } else {
        Err(anyhow!(
            "machine0-ssh: provider returned an invalid ssh address or user"
        ))
    }
}

#[cfg(test)]
fn write_cache(name: &str, ip: &str, user: &str) {
    let _ = with_cache_lock(|| write_cache_unlocked(name, ip, user));
}

fn write_cache_unlocked(name: &str, ip: &str, user: &str) {
    if let Ok(js) = serde_json::to_vec(&Endpoint {
        ip: ip.to_string(),
        user: user.to_string(),
        updated_at_ns: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    }) {
        // best-effort: the cache is an optimization; a miss re-resolves via MCP.
        let _ = std::fs::write(cache_path(name), js);
    }
}

/// Negative-cache TTL: after a failed resolve, CONTROL reads short-circuit for
/// this long instead of re-hitting the provider API — a dead/unresolvable VM
/// otherwise turns every chrome git/fs poll into a failing MCP call (subprocess
/// churn, UI glitch, and self-inflicted API rate-limiting). Interactive
/// attaches (`wake`) always retry so a pane open can still revive a parked VM.
const DOWN_TTL: Duration = Duration::from_secs(30);

fn down_path(name: &str) -> PathBuf {
    cache_dir().join(format!("{name}.down"))
}

/// Whether a down-marker written at `mtime` is still fresh at `now`. Future
/// mtimes (clock skew) count as fresh rather than erroring.
fn down_fresh(mtime: SystemTime, now: SystemTime) -> bool {
    now.duration_since(mtime)
        .map(|d| d < DOWN_TTL)
        .unwrap_or(true)
}

/// The recorded failure reason iff the down-marker is fresh.
fn read_down(name: &str) -> Option<String> {
    let p = down_path(name);
    let mtime = std::fs::metadata(&p).ok()?.modified().ok()?;
    if !down_fresh(mtime, SystemTime::now()) {
        return None;
    }
    Some(std::fs::read_to_string(&p).ok()?.trim().to_string())
}

fn note_down_unlocked(name: &str, reason: &str) {
    // best-effort: the marker is an optimization; a miss just re-resolves.
    let _ = std::fs::write(down_path(name), reason);
}

/// Record a failed provider resolve: prime the down-marker AND drop the cached
/// endpoint. Control reads consult the cache before the marker, so a surviving
/// cache entry would keep sending every poll to the dead VM's old address and
/// the backoff would never apply.
fn note_resolve_failure(name: &str, reason: &str, started_at_ns: u128) {
    let _ = with_cache_lock(|| {
        let newer_endpoint = std::fs::read(cache_path(name))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Endpoint>(&bytes).ok())
            .is_some_and(|endpoint| endpoint.updated_at_ns >= started_at_ns);
        if newer_endpoint {
            return;
        }
        note_down_unlocked(name, reason);
        let _ = std::fs::remove_file(cache_path(name)); // best-effort: the entry may already be gone
    });
}

/// Path of the "mosh doesn't work on this VM's network" marker (sibling of the
/// down-marker). Written when a mosh attach fails to establish, cleared on a
/// successful mosh session or on [`clear`] (suspend/destroy).
fn nomosh_path(name: &str) -> PathBuf {
    cache_dir().join(format!("{name}.nomosh"))
}

/// Whether to skip mosh for this VM. **Sticky** — no TTL, unlike the down-marker:
/// UDP-routability (whether the VM's network delivers mosh's ~60000-61000 UDP back
/// to the client) is a *structural* property of the path, not a transient blip, so
/// once a mosh attach times out we go straight to ssh until the VM is recreated
/// (`clear` wipes the marker). Pure over the marker's existence so the `run` branch
/// stays unit-testable without execing.
fn should_skip_mosh(marker_present: bool) -> bool {
    marker_present
}

fn nomosh_present(name: &str) -> bool {
    with_cache_lock(|| nomosh_path(name).exists()).unwrap_or(false)
}

fn note_nomosh(name: &str) {
    let _ = with_cache_lock(|| {
        // best-effort: a miss just re-probes mosh next open (pays the ~18s timeout again).
        let _ = std::fs::write(nomosh_path(name), "mosh session failed to establish");
    });
}

fn clear_nomosh(name: &str) {
    let _ = with_cache_lock(|| {
        let _ = std::fs::remove_file(nomosh_path(name)); // best-effort cleanup
    });
}

/// Drop a machine0 sandbox's cached endpoint (call on suspend/destroy so a parked
/// or gone VM's stale IP is never served to a control read). Also wipes the
/// `nomosh` marker so a recreated VM at the same name re-probes mosh.
/// An invalid name (e.g. `../x`) is ignored: it could never have produced a
/// cache file, and joining it would reach outside the cache directory.
pub fn clear(name: &str) {
    if registry::checked_name(name).is_err() {
        return;
    }
    let _ = with_cache_lock(|| {
        let _ = std::fs::remove_file(down_path(name)); // best-effort cleanup
        let _ = std::fs::remove_file(nomosh_path(name)); // best-effort cleanup
        let _ = std::fs::remove_file(cache_path(name)); // best-effort cleanup
    });
}

/// Resolve `(ip, ssh user, pane transport)` for the named sandbox. `wake`
/// (interactive pane) starts a suspended VM; otherwise (control read) peek without
/// waking, using the cache fast-path first. The transport is the owning env's
/// `[env.<name>.provider] transport` (default mosh).
fn resolve(cfg: &Config, name: &str, wake: bool) -> Result<(String, String, RemoteTransport)> {
    let transport = RemoteTransport::Mosh;
    // Control reads: trust the cache (cheap; a stale entry just fails the ssh and
    // the chrome falls back to cached glyphs). Interactive attaches always
    // re-resolve so a suspended VM is woken and the cache refreshed. (The cache
    // never drives the pane, so its lack of a transport is fine.)
    if !wake
        && let Some((cached, down)) =
            with_cache_lock(|| (read_cache_unlocked(name), read_down(name)))
    {
        if let Some((ip, user)) = cached {
            return Ok((ip, user, transport));
        }
        if let Some(reason) = down {
            return Err(anyhow!(
                "machine0-ssh: {name} recently unreachable ({reason}); backing off"
            ));
        }
    }
    resolve_providers(cfg.env.values().map(|env| &env.provider), name, |pc| {
        if pc.provider.trim() != "machine0" {
            return Ok(None);
        }
        let Some(provider) = crate::provider_factory::machine0_provider_for(pc, name) else {
            return Ok(None);
        };
        // Current-thread: one network call does not need a worker per core.
        // See `agent::provider_runtime`.
        let rt = crate::agent::provider_runtime()?;
        Ok(Some(if wake {
            rt.block_on(provider.resolve_endpoint(name))
        } else {
            rt.block_on(provider.peek_endpoint(name))
        }))
    })
}

fn resolve_providers<'a>(
    providers: impl IntoIterator<Item = &'a thegn_core::config::EnvProviderConfig>,
    name: &str,
    mut lookup: impl FnMut(
        &thegn_core::config::EnvProviderConfig,
    ) -> Result<Option<Result<(String, String)>>>,
) -> Result<(String, String, RemoteTransport)> {
    // Keep the last real provider error so the failure the user sees names the
    // actual cause instead of a generic "could not resolve".
    let mut last_err: Option<String> = None;
    let started_at_ns = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for pc in providers {
        if pc.provider.trim() != "machine0" {
            continue;
        }
        let transport = pc.transport;
        // Sandbox names are globally unique per account, so any matching
        // machine0 account can own the VM.
        let Some(res) = lookup(pc)? else {
            continue;
        };
        match res.and_then(|(ip, user)| checked_endpoint(&ip, &user).map(|()| (ip, user))) {
            Ok((ip, user)) => {
                let _ = with_cache_lock(|| {
                    write_cache_unlocked(name, &ip, &user);
                    let _ = std::fs::remove_file(down_path(name)); // best-effort cleanup
                });
                return Ok((ip, user, transport));
            }
            // Both wake and control failures prime the backoff (a failed
            // interactive attach is the same dead VM the next poll would hit).
            Err(e) => {
                let msg = format!("{e:#}");
                last_err = Some(msg);
            }
        }
    }
    if let Some(cause) = &last_err {
        note_resolve_failure(name, cause, started_at_ns);
    }
    match last_err {
        Some(cause) => Err(anyhow!(
            "machine0-ssh: could not bring up VM {name:?}: {cause}"
        )),
        None => Err(anyhow!(
            "machine0-ssh: could not resolve VM {name:?} (no machine0 env with a set \
             MACHINE0_API_KEY); provision it first"
        )),
    }
}

/// Whether a local `mosh` client is installed (`mosh --version` succeeds).
// The bridge is its own short-lived process (`thegn machine0-ssh`), never the
// event loop, so a probe subprocess is fine; `.output()` captures stdio so it
// never leaks into the pane.
#[expect(clippy::disallowed_methods)]
fn local_mosh_ok() -> bool {
    std::process::Command::new("mosh")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Whether the VM has `mosh-server` (a cheap ssh probe over the multiplexed
/// master — the mosh `--ssh` bootstrap reuses the same connection).
// Bridge subprocess (off the event loop); `.output()` captures the probe's stdio.
#[expect(clippy::disallowed_methods)]
fn mosh_server_present(shim: &ssh_shim::SshShim) -> bool {
    let Ok(mut argv) = shim.base_argv() else {
        return false;
    };
    argv.push("--".into());
    argv.push("command -v mosh-server >/dev/null 2>&1".into());
    std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Build the `mosh` argv for an interactive pane: `mosh --ssh="<ssh opts>"
/// user@ip [-- cmd]` — the inner ssh carries the managed key + pinned host key +
/// multiplex options (all but the trailing `user@ip`, which becomes mosh's host).
/// mosh allocates its own PTY (no `-tt`). Pure over the shim's argv.
fn mosh_argv(shim: &ssh_shim::SshShim, cmd: &[String]) -> Result<Vec<String>> {
    let base = shim.base_argv()?;
    // base = ["ssh", <opts…>, "user@ip"]; split the host off the end.
    let (host, opts) = base.split_last().expect("ssh base argv is non-empty");
    let ssh_opts = opts
        .iter()
        .map(|a| thegn_core::util::sh_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let mut argv = vec![
        "mosh".to_string(),
        format!("--ssh={ssh_opts}"),
        host.clone(),
    ];
    if !cmd.is_empty() {
        argv.push("--".into());
        argv.extend(cmd.iter().cloned());
    }
    Ok(argv)
}

/// Build the plain-ssh interactive/exec argv (the non-mosh branch): `ssh [-tt]
/// <opts…> user@ip [-- cmd]`. Interactive panes force PTY allocation (`-tt`);
/// captured control reads stay non-tty. Pure over the shim's argv.
///
/// ssh joins its remote-command words with spaces and the remote login shell
/// re-parses the result, so a multi-word argv (the provider wrap
/// `/bin/sh -lc <script>`) is sent as one shell-quoted word. A single word is
/// already one remote command line (the resident-bridge caller pre-quotes it)
/// and passes through verbatim.
fn ssh_argv(shim: &ssh_shim::SshShim, cmd: &[String], interactive: bool) -> Result<Vec<String>> {
    let mut argv = shim.base_argv()?;
    if interactive {
        // We own a PTY ⇒ force allocation; captured control reads stay non-tty.
        argv.insert(1, "-tt".into());
    }
    match cmd {
        [] => {}
        [line] => {
            argv.push("--".into());
            argv.push(line.clone());
        }
        words => {
            argv.push("--".into());
            argv.push(thegn_core::util::sh_join(words));
        }
    }
    Ok(argv)
}

/// Undo terminal state a failed mosh client may have left before we exec ssh into
/// the same pane: show cursor, leave the alternate screen, soft-reset (DECSTR),
/// clear SGR attributes, re-enable autowrap. Best-effort direct writes — no
/// `tput`/`reset` subprocess, and deliberately not a hard `\x1bc` RIS (which
/// clobbers scrollback on many terminals).
fn reset_terminal() {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b[?25h\x1b[?1049l\x1b[!p\x1b[0m\x1b[?7h"); // best-effort: stdout write: EPIPE on a closed |head pipe is normal
    let _ = out.flush(); // best-effort: flush: display-only
}

/// Exec ssh (or mosh) to the named machine0 VM, running `cmd` (empty ⇒ a login
/// shell). Replaces this process on the ssh path (the pane/exec owns the PTY
/// directly). The mosh path is *spawned* rather than exec'd so a failed attach
/// (e.g. the VM's network blocks mosh UDP) falls back to plain ssh in this same
/// live pane instead of leaving a dead pane; a sticky `nomosh` marker then makes
/// the next open skip mosh outright.
pub fn run(cfg: &Config, name: &str, cmd: &[String]) -> Result<()> {
    // Validate before the name reaches any cache/marker path or the provider:
    // `../x` would otherwise read, write and delete files outside the cache dir.
    let name = registry::checked_name(name).context("machine0-ssh: invalid VM name")?;
    let interactive = std::io::stdin().is_terminal();
    let (ip, user, transport) = resolve(cfg, name, interactive)?;
    let key = thegn_core::managed_ssh::read_unique_instance("machine0", name)?
        .map(|record| record.key_path)
        .filter(|path| path.exists())
        .map(Ok)
        .unwrap_or_else(|| crate::agent::sprite_ssh_keypair().map(|pair| pair.0))?;
    let shim = ssh_shim::SshShim {
        name: name.to_string(),
        ip,
        user,
        key_path: key,
        scope: None,
    };
    shim.prepare_known_hosts()
        .context("machine0-ssh: prepare the per-instance known_hosts pin")?;

    // Interactive pane over mosh (default) when the local client + the VM's
    // mosh-server are both present AND mosh isn't already known-bad for this VM.
    let try_mosh = interactive
        && transport == RemoteTransport::Mosh
        && !should_skip_mosh(nomosh_present(name))
        && local_mosh_ok()
        && mosh_server_present(&shim);

    if try_mosh {
        let margv = mosh_argv(&shim, cmd)?;
        // A client diagnostic cannot prove the remote command did not start:
        // UDP loss can hide the server's state after it releases the command.
        // Only a local spawn failure is unambiguous evidence that mosh never
        // ran, so only that case may retry the command over ssh.
        return run_mosh_attempt(
            &margv,
            || {
                note_nomosh(name);
                reset_terminal();
                let argv = ssh_argv(&shim, cmd, true)?;
                exec_ssh(&argv)
            },
            || clear_nomosh(name),
        );
    }

    // Plain ssh: chosen up front (non-mosh transport, mosh-less image, or a
    // non-tty control read), or reached by falling back from a failed mosh attach.
    let argv = ssh_argv(&shim, cmd, interactive)?;
    // CLI bridge process: hand the PTY/stdio to ssh from here.
    exec_ssh(&argv)
}

fn run_mosh_attempt(
    margv: &[String],
    on_spawn_failure: impl FnOnce() -> Result<()>,
    on_success: impl FnOnce(),
) -> Result<()> {
    let mut child = match std::process::Command::new(&margv[0])
        .args(&margv[1..])
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return on_spawn_failure(),
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "off-loop CLI bridge: wait for mosh to finish"
    )]
    let status = child.wait().context("machine0-ssh: wait for mosh")?;
    if status.success() {
        on_success();
        Ok(())
    } else {
        Err(anyhow!("machine0-ssh: mosh session exited with {status}"))
    }
}

/// Replace this process with ssh (Unix: `exec` — ssh owns the PTY/stdio and we
/// never return on success). The machine0 bridge is a Unix/sprite feature; the
/// off-Unix arm below exists only so the Windows cross-check compiles.
#[cfg(unix)]
fn exec_ssh(argv: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
    Err(err).with_context(|| format!("machine0-ssh: exec {}", argv.join(" ")))
}

/// Off-Unix: no `exec`; spawn ssh, wait, and propagate its exit code.
#[cfg(not(unix))]
fn exec_ssh(argv: &[String]) -> Result<()> {
    let status = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .status()
        .with_context(|| format!("machine0-ssh: spawn {}", argv.join(" ")))?;
    std::process::exit(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn down_marker_freshness_window() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(down_fresh(now, now));
        assert!(down_fresh(now - Duration::from_secs(29), now));
        assert!(!down_fresh(now - Duration::from_secs(31), now));
        // Future mtime (clock skew) is fresh, not an error.
        assert!(down_fresh(now + Duration::from_secs(5), now));
    }

    #[test]
    fn nomosh_marker_is_sticky_selection() {
        // Sticky: presence ⇒ skip mosh, absence ⇒ attempt it. No time input,
        // unlike the down-marker's freshness window.
        assert!(should_skip_mosh(true), "marker present ⇒ skip mosh");
        assert!(!should_skip_mosh(false), "no marker ⇒ attempt mosh");
    }

    #[test]
    #[cfg(unix)]
    fn mosh_nonzero_exit_with_ambiguous_diagnostic_does_not_replay_command() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let ssh_invocations = AtomicUsize::new(0);
        let marker_written = AtomicBool::new(false);
        let margv = [
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf '%s\\n' 'mosh: Did not find mosh server startup message.' >&2; exit 1"
                .to_string(),
        ];
        let result = run_mosh_attempt(
            &margv,
            || {
                marker_written.store(true, Ordering::SeqCst);
                ssh_invocations.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            || {},
        );

        assert!(result.is_err());
        assert_eq!(ssh_invocations.load(Ordering::SeqCst), 0);
        assert!(!marker_written.load(Ordering::SeqCst));
    }

    #[cfg(unix)]
    #[test]
    fn mosh_spawn_failure_falls_back_to_ssh_and_marks_unavailable() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let ssh_invocations = AtomicUsize::new(0);
        let marker_written = AtomicBool::new(false);
        let margv = ["/missing/machine0-mosh-client".to_string()];
        let result = run_mosh_attempt(
            &margv,
            || {
                marker_written.store(true, Ordering::SeqCst);
                ssh_invocations.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            || {},
        );

        assert!(result.is_ok());
        assert_eq!(ssh_invocations.load(Ordering::SeqCst), 1);
        assert!(marker_written.load(Ordering::SeqCst));
    }

    #[test]
    fn ssh_argv_forces_tty_and_appends_cmd() {
        let shim = ssh_shim::SshShim {
            name: "m0-dev".into(),
            ip: "203.0.113.9".into(),
            user: "root".into(),
            key_path: "/state/ssh/id".into(),
            scope: None,
        };
        // Interactive: -tt injected right after "ssh"; host trails.
        let argv = ssh_argv(&shim, &[], true).unwrap();
        assert_eq!(argv[0], "ssh");
        assert_eq!(argv[1], "-tt");
        assert_eq!(argv.last().map(String::as_str), Some("root@203.0.113.9"));
        // Non-interactive control read: no forced PTY.
        let argv = ssh_argv(&shim, &[], false).unwrap();
        assert!(
            !argv.iter().any(|a| a == "-tt"),
            "no -tt when non-tty: {argv:?}"
        );
        // A command is appended after `--`, as one remote command line.
        let argv = ssh_argv(
            &shim,
            &["/bin/sh".into(), "-lc".into(), "echo hi".into()],
            true,
        )
        .unwrap();
        let dd = argv.iter().position(|a| a == "--").expect("-- present");
        assert_eq!(&argv[dd + 1..], &["/bin/sh -lc 'echo hi'"]);
    }

    /// ssh hands `argv[after --].join(" ")` to the remote login shell. The
    /// provider wrap (`/bin/sh -lc <script>`) must survive that re-parse with
    /// the script intact, or `cd <dir> && gh …` runs `sh -lc cd` and then `gh`
    /// in the remote home directory.
    #[test]
    #[cfg(unix)]
    #[expect(
        clippy::disallowed_methods,
        reason = "test: run a local sh to model the remote shell's re-parse"
    )]
    fn ssh_argv_keeps_a_provider_script_one_word_through_the_remote_shell() {
        let shim = ssh_shim::SshShim {
            name: "m0-dev".into(),
            ip: "203.0.113.9".into(),
            user: "root".into(),
            key_path: "/state/ssh/id".into(),
            scope: None,
        };
        let script = "printf '%s|' \"$0\" in-script".to_string();
        let argv = ssh_argv(&shim, &["/bin/sh".into(), "-c".into(), script], false).unwrap();
        let dd = argv.iter().position(|a| a == "--").expect("-- present");
        // What OpenSSH sends as the remote command line.
        let remote_line = argv[dd + 1..].join(" ");
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &remote_line])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "/bin/sh|in-script|",
            "the script must reach the inner sh as one -c argument: {remote_line}"
        );

        // A single pre-quoted remote command line passes through verbatim.
        let argv = ssh_argv(&shim, &["'thegn' 'bridge'".into()], false).unwrap();
        let dd = argv.iter().position(|a| a == "--").expect("-- present");
        assert_eq!(&argv[dd + 1..], &["'thegn' 'bridge'"]);
    }

    #[test]
    fn mosh_argv_splits_host_and_carries_ssh_opts() {
        let shim = ssh_shim::SshShim {
            name: "m0-dev".into(),
            ip: "203.0.113.9".into(),
            user: "root".into(),
            key_path: "/state/ssh/id".into(),
            scope: None,
        };
        let argv = mosh_argv(&shim, &[]).unwrap();
        assert_eq!(argv[0], "mosh");
        assert!(argv[1].starts_with("--ssh="));
        assert!(argv[1].contains("ssh"), "inner ssh opts present: {argv:?}");
        assert!(
            !argv[1].contains("root@203.0.113.9"),
            "host is split off the --ssh opts"
        );
        assert_eq!(argv[2], "root@203.0.113.9");
        // With a command, it is appended after `--`.
        let argv = mosh_argv(&shim, &["/bin/sh".into(), "-lc".into(), "echo hi".into()]).unwrap();
        let dd = argv.iter().position(|a| a == "--").expect("-- present");
        assert_eq!(&argv[dd + 1..], &["/bin/sh", "-lc", "echo hi"]);
    }

    #[test]
    fn clear_ignores_a_name_that_escapes_the_cache_dir() {
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(cache_dir()).unwrap();
        // cache_dir() is <thegn_dir>/machine0, so "../victim" names
        // <thegn_dir>/victim.json — a file the bridge does not own.
        let victim = state.thegn_dir().join("victim.json");
        std::fs::write(&victim, b"{}").unwrap();
        clear("../victim");
        assert!(
            victim.exists(),
            "clear must not delete outside the cache dir"
        );
        // A valid name is still cleared.
        write_cache("m0-dev", "203.0.113.9", "root");
        std::fs::write(down_path("m0-dev"), "unreachable").unwrap();
        note_nomosh("m0-dev");
        assert!(cache_path("m0-dev").exists());
        clear("m0-dev");
        assert!(!cache_path("m0-dev").exists());
        assert!(!down_path("m0-dev").exists());
        assert!(!nomosh_path("m0-dev").exists());
    }

    #[test]
    fn run_refuses_an_invalid_name_before_touching_the_cache() {
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(cache_dir()).unwrap();
        let planted = state.thegn_dir().join("planted.json");
        std::fs::write(&planted, br#"{"ip":"203.0.113.9","user":"root"}"#).unwrap();
        let err = run(&Config::default(), "../planted", &[]).unwrap_err();
        assert!(
            format!("{err:#}").contains("invalid VM name"),
            "refused up front: {err:#}"
        );
    }

    #[test]
    fn a_failed_resolve_makes_control_reads_back_off_instead_of_using_the_cache() {
        let _state = crate::testenv::IsolatedState::new();
        // An earlier successful resolve cached the endpoint…
        write_cache("m0-dev", "203.0.113.9", "root");
        // …then the provider search failed. The failure path itself retires it.
        let provider = thegn_core::config::EnvProviderConfig {
            api_version: None,
            provider: "machine0".into(),
            ..Default::default()
        };
        let result = resolve_providers([&provider], "m0-dev", |_| {
            Ok(Some(Err(anyhow!("VM not RUNNING"))))
        });
        assert!(result.is_err());
        let err = resolve(&Config::default(), "m0-dev", false).unwrap_err();
        assert!(
            format!("{err:#}").contains("backing off"),
            "control read must honour the down-marker, not the stale cache: {err:#}"
        );
    }

    #[test]
    fn a_later_provider_account_can_succeed_after_an_earlier_miss() {
        let _state = crate::testenv::IsolatedState::new();
        let providers = [
            thegn_core::config::EnvProviderConfig {
                api_version: None,
                provider: "machine0".into(),
                ..Default::default()
            },
            thegn_core::config::EnvProviderConfig {
                api_version: None,
                provider: "machine0".into(),
                ..Default::default()
            },
        ];
        let mut calls = 0;
        let resolved = resolve_providers(providers.iter(), "m0-dev", |_| {
            calls += 1;
            if calls == 1 {
                Ok(Some(Err(anyhow!("VM not found in this account"))))
            } else {
                Ok(Some(Ok(("203.0.113.10".into(), "root".into()))))
            }
        })
        .unwrap();
        assert_eq!(resolved.0, "203.0.113.10");
        assert_eq!(calls, 2);
        assert_eq!(
            read_cache_unlocked("m0-dev"),
            Some(("203.0.113.10".into(), "root".into()))
        );
        assert!(!down_path("m0-dev").exists());
    }

    #[test]
    fn an_older_failed_lookup_cannot_remove_a_newer_success() {
        let _state = crate::testenv::IsolatedState::new();
        write_cache("m0-dev", "203.0.113.10", "root");
        note_resolve_failure("m0-dev", "older lookup failed", 0);
        assert_eq!(
            read_cache_unlocked("m0-dev"),
            Some(("203.0.113.10".into(), "root".into()))
        );
        assert!(!down_path("m0-dev").exists());
    }

    #[test]
    fn checked_endpoint_accepts_addresses_and_refuses_option_text() {
        assert!(checked_endpoint("203.0.113.9", "root").is_ok());
        assert!(checked_endpoint("2001:db8::9", "ubuntu").is_ok());
        assert!(checked_endpoint("build-host-1.example.com", "dev_user.1").is_ok());
        for (ip, user) in [
            ("203.0.113.9", "-oProxyCommand=touch /tmp/pwned"),
            ("203.0.113.9", "root@evil"),
            ("203.0.113.9", ""),
            ("-oProxyCommand=sh", "root"),
            ("203.0.113.9 -v", "root"),
            ("evil@203.0.113.9", "root"),
            ("", "root"),
            ("203.0.113.9\n", "root"),
        ] {
            assert!(checked_endpoint(ip, user).is_err(), "{ip:?} / {user:?}");
        }
    }

    #[test]
    fn a_provider_endpoint_that_would_inject_ssh_options_is_refused_and_not_cached() {
        let _state = crate::testenv::IsolatedState::new();
        let provider = thegn_core::config::EnvProviderConfig {
            api_version: None,
            provider: "machine0".into(),
            ..Default::default()
        };
        let err = resolve_providers([&provider], "m0-dev", |_| {
            Ok(Some(Ok((
                "203.0.113.9".into(),
                "-oProxyCommand=touch /tmp/pwned".into(),
            ))))
        })
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("invalid ssh address or user"), "{text}");
        assert!(!text.contains("ProxyCommand"), "remote text echoed: {text}");
        assert!(!cache_path("m0-dev").exists(), "refused endpoint cached");
    }

    #[test]
    fn a_planted_cache_entry_with_option_text_is_a_miss() {
        let _state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(cache_dir()).unwrap();
        std::fs::write(
            cache_path("m0-dev"),
            br#"{"ip":"203.0.113.9","user":"-oProxyCommand=touch /tmp/pwned"}"#,
        )
        .unwrap();
        assert_eq!(read_cache_unlocked("m0-dev"), None);
        // The control read falls through to the provider (none configured)
        // rather than handing the planted user to ssh.
        let err = resolve(&Config::default(), "m0-dev", false).unwrap_err();
        assert!(
            format!("{err:#}").contains("could not resolve"),
            "planted entry must not resolve: {err:#}"
        );
    }

    #[test]
    fn argv_builders_refuse_an_invalid_name() {
        let shim = ssh_shim::SshShim {
            name: "../m0".into(),
            ip: "203.0.113.9".into(),
            user: "root".into(),
            key_path: "/state/ssh/id".into(),
            scope: None,
        };

        assert!(ssh_argv(&shim, &[], true).is_err());
        assert!(mosh_argv(&shim, &[]).is_err());
    }
}
