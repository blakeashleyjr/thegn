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
}

fn cache_dir() -> PathBuf {
    thegn_core::util::thegn_dir().join("machine0")
}

fn cache_path(name: &str) -> PathBuf {
    cache_dir().join(format!("{name}.json"))
}

fn read_cache(name: &str) -> Option<(String, String)> {
    let ep: Endpoint = serde_json::from_slice(&std::fs::read(cache_path(name)).ok()?).ok()?;
    (!ep.ip.is_empty()).then_some((ep.ip, ep.user))
}

fn write_cache(name: &str, ip: &str, user: &str) {
    let _ = std::fs::create_dir_all(cache_dir()); // best-effort: dir prep: a later write reports the real failure
    if let Ok(js) = serde_json::to_vec(&Endpoint {
        ip: ip.to_string(),
        user: user.to_string(),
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

fn note_down(name: &str, reason: &str) {
    let _ = std::fs::create_dir_all(cache_dir()); // best-effort: dir prep: a later write reports the real failure
    // best-effort: the marker is an optimization; a miss just re-resolves.
    let _ = std::fs::write(down_path(name), reason);
}

/// Record a failed provider resolve: prime the down-marker AND drop the cached
/// endpoint. Control reads consult the cache before the marker, so a surviving
/// cache entry would keep sending every poll to the dead VM's old address and
/// the backoff would never apply.
fn note_resolve_failure(name: &str, reason: &str) {
    note_down(name, reason);
    let _ = std::fs::remove_file(cache_path(name)); // best-effort: cleanup: the entry may already be gone; a failed removal never fails the caller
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
    nomosh_path(name).exists()
}

fn note_nomosh(name: &str) {
    let _ = std::fs::create_dir_all(cache_dir()); // best-effort: dir prep: a later write reports the real failure
    // best-effort: a miss just re-probes mosh next open (pays the ~18s timeout again).
    let _ = std::fs::write(nomosh_path(name), "mosh session failed to establish");
}

fn clear_nomosh(name: &str) {
    let _ = std::fs::remove_file(nomosh_path(name)); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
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
    let _ = std::fs::remove_file(down_path(name)); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    let _ = std::fs::remove_file(nomosh_path(name)); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    let _ = std::fs::remove_file(cache_path(name)); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
}

/// Resolve `(ip, ssh user, pane transport)` for the named sandbox. `wake`
/// (interactive pane) starts a suspended VM; otherwise (control read) peek without
/// waking, using the cache fast-path first. The transport is the owning env's
/// `[env.<name>.provider] transport` (default mosh).
fn resolve(cfg: &Config, name: &str, wake: bool) -> Result<(String, String, RemoteTransport)> {
    let mut transport = RemoteTransport::Mosh;
    // Control reads: trust the cache (cheap; a stale entry just fails the ssh and
    // the chrome falls back to cached glyphs). Interactive attaches always
    // re-resolve so a suspended VM is woken and the cache refreshed. (The cache
    // never drives the pane, so its lack of a transport is fine.)
    if !wake && let Some((ip, user)) = read_cache(name) {
        return Ok((ip, user, transport));
    }
    // Control reads back off while a fresh down-marker stands — one `stat` +
    // small read instead of a per-poll MCP call against a VM that just failed.
    if !wake && let Some(reason) = read_down(name) {
        return Err(anyhow!(
            "machine0-ssh: {name} recently unreachable ({reason}); backing off"
        ));
    }
    // Keep the last real provider error so the failure the user sees names the
    // actual cause (quota/limit, not-RUNNING, ssh-auth) instead of a generic
    // "could not resolve" — the true reason (e.g. MACHINE_LIMIT_REACHED) would
    // otherwise be swallowed here after only priming the down-marker.
    let mut last_err: Option<String> = None;
    for envc in cfg.env.values() {
        let pc = &envc.provider;
        if pc.provider.trim() != "machine0" {
            continue;
        }
        transport = pc.transport;
        // Sandbox names are globally unique per account, so any machine0 env with
        // a resolvable key works (mirrors `vps_bridge::resolve_ip`).
        let Some(provider) = crate::provider_factory::machine0_provider_for(pc, name) else {
            continue;
        };
        // Current-thread: one network call does not need a worker per core.
        // See `agent::provider_runtime`.
        let rt = crate::agent::provider_runtime()?;
        let res = if wake {
            rt.block_on(provider.resolve_endpoint(name))
        } else {
            rt.block_on(provider.peek_endpoint(name))
        };
        match res {
            Ok((ip, user)) => {
                write_cache(name, &ip, &user);
                let _ = std::fs::remove_file(down_path(name)); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
                return Ok((ip, user, transport));
            }
            // Both wake and control failures prime the backoff (a failed
            // interactive attach is the same dead VM the next poll would hit).
            Err(e) => {
                let msg = format!("{e:#}");
                note_resolve_failure(name, &msg);
                last_err = Some(msg);
            }
        }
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
fn ssh_argv(shim: &ssh_shim::SshShim, cmd: &[String], interactive: bool) -> Result<Vec<String>> {
    let mut argv = shim.base_argv()?;
    if interactive {
        // We own a PTY ⇒ force allocation; captured control reads stay non-tty.
        argv.insert(1, "-tt".into());
    }
    if !cmd.is_empty() {
        argv.push("--".into());
        argv.extend(cmd.iter().cloned());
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
        // SPAWN (not exec) so we survive a mosh failure and can fall back to ssh
        // in this same live pane. mosh owns our stdio/TTY while it runs; this
        // bridge is an off-loop CLI process, so a blocking child wait is fine.
        #[expect(
            clippy::disallowed_methods,
            reason = "off-loop CLI bridge: block on the mosh child so a UDP-blocked \
                      timeout falls back to ssh instead of killing the pane"
        )]
        let status = std::process::Command::new(&margv[0])
            .args(&margv[1..])
            .status();
        match status {
            // Clean mosh session (incl. a normal logout) → mosh works here; drop
            // any stale marker and close the pane as usual.
            Ok(s) if s.success() => {
                clear_nomosh(name);
                return Ok(());
            }
            // Non-zero exit (the UDP-blocked "Timed out waiting for server" case
            // exits non-zero after ~18s) or a spawn error → remember mosh is bad
            // for this VM, reset the terminal mosh may have dirtied, and fall
            // through to the plain-ssh exec below.
            _ => {
                note_nomosh(name);
                reset_terminal();
            }
        }
    }

    // Plain ssh: chosen up front (non-mosh transport, mosh-less image, or a
    // non-tty control read), or reached by falling back from a failed mosh attach.
    let argv = ssh_argv(&shim, cmd, interactive)?;
    // CLI bridge process: hand the PTY/stdio to ssh from here.
    exec_ssh(&argv)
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
    fn ssh_argv_forces_tty_and_appends_cmd() {
        let shim = ssh_shim::SshShim {
            name: "m0-dev".into(),
            ip: "203.0.113.9".into(),
            user: "root".into(),
            key_path: "/state/ssh/id".into(),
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
        // A command is appended after `--`.
        let argv = ssh_argv(
            &shim,
            &["/bin/sh".into(), "-lc".into(), "echo hi".into()],
            true,
        )
        .unwrap();
        let dd = argv.iter().position(|a| a == "--").expect("-- present");
        assert_eq!(&argv[dd + 1..], &["/bin/sh", "-lc", "echo hi"]);
    }

    #[test]
    fn mosh_argv_splits_host_and_carries_ssh_opts() {
        let shim = ssh_shim::SshShim {
            name: "m0-dev".into(),
            ip: "203.0.113.9".into(),
            user: "root".into(),
            key_path: "/state/ssh/id".into(),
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
        let state = thegn_core::testenv::IsolatedState::new();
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
        assert!(cache_path("m0-dev").exists());
        clear("m0-dev");
        assert!(!cache_path("m0-dev").exists());
    }

    #[test]
    fn run_refuses_an_invalid_name_before_touching_the_cache() {
        let state = thegn_core::testenv::IsolatedState::new();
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
        let _state = thegn_core::testenv::IsolatedState::new();
        // An earlier successful resolve cached the endpoint…
        write_cache("m0-dev", "203.0.113.9", "root");
        // …then an interactive attach failed to bring the VM up.
        note_resolve_failure("m0-dev", "VM not RUNNING");
        let err = resolve(&Config::default(), "m0-dev", false).unwrap_err();
        assert!(
            format!("{err:#}").contains("backing off"),
            "control read must honour the down-marker, not the stale cache: {err:#}"
        );
    }

    #[test]
    fn argv_builders_refuse_an_invalid_name() {
        let shim = ssh_shim::SshShim {
            name: "../m0".into(),
            ip: "203.0.113.9".into(),
            user: "root".into(),
            key_path: "/state/ssh/id".into(),
        };

        assert!(ssh_argv(&shim, &[], true).is_err());
        assert!(mosh_argv(&shim, &[]).is_err());
    }
}
