//! `BridgeSupervisor` — makes the resident bridge agent *live* in the running
//! app. For a remote/provider worktree it spawns the agent (over the worktree's
//! transport), registers it so `thegn-svc::git` routes that worktree's git /
//! ops through the persistent connection, and forwards the agent's `fs.watch`
//! stream into the event loop as model refreshes. Tears the bridge down on
//! worktree close. Modeled on [`crate::lsp::LspSupervisor`].
//!
//! Notification is injected as a closure (`on_event`) rather than holding the
//! termwiz `TerminalWaker` / `RefreshKind` directly, so the supervisor is
//! unit-testable without a terminal and stays decoupled from the loop's channels.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

use sha2::{Digest, Sha256};

use thegn_core::host::Arch;
use thegn_core::placement::Placement;
use thegn_core::remote::GitLoc;
use thegn_svc::bridge::{self, BridgeClient};
use thegn_svc::provider::{ExecControl, ExecFrame, ExecSession, ExecSpec, Provider};

/// Fired on every `fs.watch` event from any connected bridge — wired to
/// `refresh_tx.send(RefreshKind::Model)` + `waker.wake()` by `run.rs`.
type OnEvent = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct BridgeSupervisor {
    inner: Arc<Inner>,
}

struct Inner {
    on_event: OnEvent,
    /// bridge_key → live client.
    conns: Mutex<HashMap<String, Arc<BridgeClient>>>,
    /// host worktree path → bridge_key, so the close thread (which only has the
    /// path, and runs *after* the DB row is deleted) can find what to drop.
    paths: Mutex<HashMap<String, String>>,
    /// host worktree path → connects still spawning for it. A close that lands
    /// while the agent is being spawned finds nothing in `conns`/`paths` yet;
    /// it bumps the epoch here instead, so the late connect drops its client
    /// rather than registering a bridge for a closed worktree.
    connecting: Mutex<HashMap<String, Connecting>>,
}

struct Connecting {
    in_flight: usize,
    epoch: u64,
}

/// One in-flight [`BridgeSupervisor::connect`] for a host path; released on drop.
pub(crate) struct ConnectTicket {
    inner: Arc<Inner>,
    host_path: String,
    epoch: u64,
}

impl Drop for ConnectTicket {
    fn drop(&mut self) {
        let mut connecting = self
            .inner
            .connecting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = connecting.get_mut(&self.host_path) {
            entry.in_flight = entry.in_flight.saturating_sub(1);
            if entry.in_flight == 0 {
                connecting.remove(&self.host_path);
            }
        }
    }
}

impl BridgeSupervisor {
    pub fn new(on_event: OnEvent) -> BridgeSupervisor {
        BridgeSupervisor {
            inner: Arc::new(Inner {
                on_event,
                conns: Mutex::new(HashMap::new()),
                paths: Mutex::new(HashMap::new()),
                connecting: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Already connected for this loc?
    pub fn is_connected(&self, loc: &GitLoc) -> bool {
        bridge::bridge_key(loc)
            .map(|k| self.inner.conns.lock().unwrap().contains_key(&k))
            .unwrap_or(false)
    }

    /// Spawn the agent via `cmd`, then register it + start the fs.watch forwarder.
    /// `host_path` is the local worktree path (the close thread's disconnect key).
    /// Best-effort: a spawn failure is logged and leaves the per-op git path as
    /// the fallback (no panic, never blocks — call off the event loop).
    pub(crate) fn connect_with_ticket(
        &self,
        loc: &GitLoc,
        workdir: &str,
        host_path: &str,
        cmd: Command,
        ticket: ConnectTicket,
    ) {
        if bridge::bridge_key(loc).is_none() || self.is_connected(loc) {
            return;
        }
        match BridgeClient::spawn(cmd) {
            Ok(client) => {
                self.register_client(loc, workdir, host_path, Arc::new(client), Some(&ticket));
            }
            Err(e) => thegn_core::msg::warn(&format!("bridge connect failed: {e}")),
        }
    }

    /// Like [`connect`](Self::connect) but over a provider's **native exec API** (no vendor CLI):
    /// run `thegn bridge` via `provider.open_exec(tty=false)` and talk to it over
    /// the resulting [`ExecSession`] channels. `rt` is the host runtime handle the
    /// session's driver task lives on. Best-effort: a failure leaves the per-op
    /// (CLI) git path as the fallback, same as [`connect`](Self::connect).
    pub(crate) fn connect_native(&self, args: NativeBridgeArgs<'_>, ticket: ConnectTicket) {
        let NativeBridgeArgs {
            loc,
            workdir,
            host_path,
            provider,
            sandbox_id,
            bridge,
            rt,
        } = args;
        if bridge::bridge_key(loc).is_none() || self.is_connected(loc) {
            return;
        }
        match open_bridge_native(&provider, &sandbox_id, bridge, &rt) {
            Ok(client) => {
                self.register_client(loc, workdir, host_path, Arc::new(client), Some(&ticket));
            }
            Err(e) => thegn_core::msg::warn(&format!("native bridge connect failed: {e}")),
        }
    }

    /// Test seam: register an already-connected
    /// client and forward its `fs.watch(workdir)` events through `on_event`.
    #[cfg(test)]
    pub(crate) fn connect_client(
        &self,
        loc: &GitLoc,
        workdir: &str,
        host_path: &str,
        client: Arc<BridgeClient>,
    ) {
        self.register_client(loc, workdir, host_path, client, None);
    }

    /// Mark a connect for `host_path` as in flight (see `Inner::connecting`).
    pub(crate) fn begin_connect(&self, host_path: &str) -> ConnectTicket {
        let mut connecting = self
            .inner
            .connecting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = connecting
            .entry(host_path.to_string())
            .or_insert(Connecting {
                in_flight: 0,
                epoch: 0,
            });
        entry.in_flight += 1;
        ConnectTicket {
            inner: self.inner.clone(),
            host_path: host_path.to_string(),
            epoch: entry.epoch,
        }
    }

    /// Register `client` unless `ticket`'s worktree was disconnected while it
    /// was being spawned. The check and the registration happen under the
    /// `connecting` lock, so a concurrent [`disconnect_path`](Self::disconnect_path)
    /// either cancels the ticket first or finds the registered bridge.
    fn register_client(
        &self,
        loc: &GitLoc,
        workdir: &str,
        host_path: &str,
        client: Arc<BridgeClient>,
        ticket: Option<&ConnectTicket>,
    ) {
        let Some(key) = bridge::bridge_key(loc) else {
            return;
        };
        {
            let connecting = self
                .inner
                .connecting
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ticket) = ticket
                && connecting
                    .get(&ticket.host_path)
                    .is_none_or(|entry| entry.epoch != ticket.epoch)
            {
                tracing::debug!(target: "thegn::bridge", worktree = host_path, "worktree closed while its bridge connected; dropping the bridge");
                return;
            }
            let mut conns = self.inner.conns.lock().unwrap();
            if conns.contains_key(&key) {
                return;
            }
            conns.insert(key.clone(), client.clone());
            drop(conns);
            self.inner
                .paths
                .lock()
                .unwrap()
                .insert(host_path.to_string(), key.clone());
            bridge::register(&key, client.clone());
        }
        if let Ok(rx) = client.watch(workdir) {
            let on_event = self.inner.on_event.clone();
            // Weak on both sides: the pump must neither keep the agent alive
            // after a disconnect nor keep the supervisor's maps alive.
            let inner = Arc::downgrade(&self.inner);
            let watched = Arc::downgrade(&client);
            thegn_core::thread_name::try_spawn_named("thegn-brfswatch",
                move || {
                    // Housekeeping: an fs-watch event pump that lives as long as
                    // the client; nobody blocks on the notification it relays.
                    crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
                    // Ends when the client drops or its stream closes (Sender
                    // gone → recv errs).
                    while rx.recv().is_ok() {
                        while rx.try_recv().is_ok() {} // coalesce a burst into one refresh
                        (on_event)();
                    }
                    // Still held by the registry ⇒ nobody disconnected it: the
                    // agent or its transport died. Unregister the dead client
                    // so git falls back to the per-op path and the next
                    // connect respawns the agent.
                    if let (Some(inner), Some(dead)) = (inner.upgrade(), watched.upgrade()) {
                        inner.drop_dead(&key, &dead);
                    }
                })
                .inspect_err(|e| {
                    tracing::warn!(target: "thegn::bridge", error = %e, "bridge fs-watch pump failed to spawn");
                })
                .ok(); // best-effort: spawn failure is now logged above
        }
    }

    /// Disconnect a worktree's bridge (on close) by host worktree path — the
    /// close thread only has the path, and runs after the DB row (and thus the
    /// provider key) is gone. Unregisters + drops the client, which kills the
    /// agent and ends the forwarder thread (channel closes).
    pub fn disconnect_path(&self, host_path: &str) {
        self.disconnect_path_then(host_path, || {});
    }

    /// Explicit close holds the registration lock from the epoch bump through
    /// removing all three registrations, so it cannot interleave with a death
    /// cleanup and a reconnect that installs a replacement under the same key.
    fn disconnect_path_then(&self, host_path: &str, after_path_removed: impl FnOnce()) {
        let mut connecting = self
            .inner
            .connecting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = connecting.get_mut(host_path) {
            // A connect still spawning for this worktree must not register.
            entry.epoch = entry.epoch.wrapping_add(1);
        }
        let key = self.inner.paths.lock().unwrap().remove(host_path);
        after_path_removed();
        if let Some(key) = key {
            self.drop_by_key(&key);
        }
        drop(connecting);
    }

    fn drop_by_key(&self, key: &str) {
        let mut conns = self.inner.conns.lock().unwrap();
        let removed = conns.remove(key);
        bridge::drop_key(key);
        self.inner.paths.lock().unwrap().retain(|_, k| k != key);
        drop(conns);
        drop(removed);
    }
}

impl Inner {
    /// Unregister `dead` (a client whose stream closed on its own) unless the
    /// key was already disconnected or re-registered with another client. Runs
    /// under the `connecting` lock like `BridgeSupervisor::register_client`, so
    /// a concurrent reconnect cannot have its fresh registration removed.
    fn drop_dead(&self, key: &str, dead: &Arc<BridgeClient>) {
        let _registering = self
            .connecting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut conns = self
            .conns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !conns
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, dead))
        {
            return;
        }
        let removed = conns.remove(key);
        // Keep `conns` locked until the registry and path maps are cleared so
        // `is_connected()` cannot publish a half-removed connection.
        bridge::drop_key(key);
        self.paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, k| k != key);
        drop(conns);
        drop(removed);
        tracing::warn!(target: "thegn::bridge", "resident bridge connection closed; falling back to per-op git until it reconnects");
    }
}

/// Process-global supervisor handle, set once by the event loop, so the
/// fire-and-forget worktree-close thread (a free function with only the path)
/// can tear the bridge down. `None` until `set_global` runs.
static GLOBAL: OnceLock<BridgeSupervisor> = OnceLock::new();

pub fn set_global(sup: BridgeSupervisor) {
    let _ = GLOBAL.set(sup); // best-effort: first-set-wins: the first supervisor serves for the process
}

/// Disconnect a worktree's bridge by path (called from the close thread).
pub fn disconnect_path(host_path: &str) {
    if let Some(g) = GLOBAL.get() {
        g.disconnect_path(host_path);
    }
}

/// Read-only automatic-collection guard; never reconnect or drop a bridge.
pub(crate) fn automatic_cleanup_resources_absent(path: &str) -> Result<(), String> {
    if let Some(global) = GLOBAL.get() {
        let paths = global
            .inner
            .paths
            .lock()
            .map_err(|_| "bridge registry unavailable")?;
        if paths.contains_key(path) {
            return Err("attached bridge requires explicit owned cleanup".into());
        }
    }
    Ok(())
}

/// Provider-private root for content-addressed resident bridge installs.
pub const BRIDGE_ROOT: &str = "/var/tmp/thegn-bridge";

/// Verified resident bridge executable installed for exact local bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidentBridge {
    path: String,
    sha256: String,
}

pub(crate) struct NativeBridgeArgs<'a> {
    pub(crate) loc: &'a GitLoc,
    pub(crate) workdir: &'a str,
    pub(crate) host_path: &'a str,
    pub(crate) provider: Provider,
    pub(crate) sandbox_id: String,
    pub(crate) bridge: &'a ResidentBridge,
    pub(crate) rt: tokio::runtime::Handle,
}

impl ResidentBridge {
    /// Construct a resident bridge reference from a lowercase SHA-256 digest.
    pub fn from_digest(hex: &str) -> Option<Self> {
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return None;
        }
        Some(Self {
            path: format!("{BRIDGE_ROOT}/{hex}/thegn"),
            sha256: hex.to_string(),
        })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

/// Bind the remote path to the digest of the exact local executable bytes.
pub fn resident_bridge_for(data: &[u8]) -> ResidentBridge {
    let sha256 = thegn_core::util::hex_lower(Sha256::digest(data));
    ResidentBridge::from_digest(&sha256).expect("SHA-256 digest is lowercase hex")
}

/// Return the content-addressed parent directory for a resident bridge.
pub fn resident_bridge_dir(bridge: &ResidentBridge) -> String {
    format!("{BRIDGE_ROOT}/{}", bridge.sha256())
}

const VERIFY_EXEC: &str = r#"p=$1; want=$2; shift 2; got=$(sha256sum -- "$p" 2>/dev/null) || { echo 'thegn: cannot hash the resident bridge' >&2; exit 126; }; [ "${got%% *}" = "$want" ] || { echo 'thegn: resident bridge digest mismatch' >&2; exit 126; }; exec "$p" "$@""#;

/// Run a native executable only after its current bytes match the install digest.
pub fn verified_exec_argv(bridge: &ResidentBridge, args: &[String]) -> Vec<String> {
    let mut argv = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        VERIFY_EXEC.to_string(),
        "thegn-bridge".to_string(),
        bridge.path().to_string(),
        bridge.sha256().to_string(),
    ];
    argv.extend_from_slice(args);
    argv
}

/// Operator-facing explanation shared by every "no bridge found" message.
pub const BRIDGE_MISSING_HINT: &str = "provider connects run without a resident bridge; release \
     archives and Homebrew ship `thegn-musl` beside `thegn` — reinstall, place it next to the \
     thegn executable, or set THEGN_BRIDGE_BINARY to a static x86_64-linux-musl thegn";

/// Any local static-musl `thegn` that could be pushed into a remote env, whatever
/// its CPU: the "is a bridge available at all" question. An install picks its
/// file with `bridge_for_sandbox`. Resolution: `THEGN_BRIDGE_BINARY` env (an
/// explicit artifact path, e.g. set by the nix wrapper) → else a `thegn-musl`
/// sitting next to the running executable → else a `thegn-musl-<arch>` there →
/// else none. We never offer the running exe itself: it's likely a
/// glibc/host-arch build, wrong for the env's musl/Firecracker target.
pub fn bridge_binary_path() -> Option<PathBuf> {
    let (explicit, dir) = bridge_sources();
    any_bridge_in(explicit.as_deref(), dir.as_deref())
}

fn any_bridge_in(explicit: Option<&Path>, dir: Option<&Path>) -> Option<PathBuf> {
    let adjacent = dir.into_iter().flat_map(|dir| {
        [
            dir.join("thegn-musl"),
            dir.join(bridge_artifact_name(Arch::Amd64)),
            dir.join(bridge_artifact_name(Arch::Arm64)),
        ]
    });
    explicit
        .map(Path::to_path_buf)
        .into_iter()
        .chain(adjacent)
        .find(|path| path.is_file())
}

/// `THEGN_BRIDGE_BINARY`, and the directory of the running executable.
fn bridge_sources() -> (Option<PathBuf>, Option<PathBuf>) {
    let explicit = std::env::var("THEGN_BRIDGE_BINARY").ok().map(PathBuf::from);
    // `self_exe_path`: a rebuilt-in-place binary reads back as `<path>
    // (deleted)`, whose `.parent()` is the right directory only by accident of
    // the marker containing no separator — and whose sibling probe would then
    // still work, but on a path we never validated. Resolve it properly.
    let dir = thegn_core::util::self_exe_path().and_then(|exe| exe.parent().map(Path::to_path_buf));
    (explicit, dir)
}

/// File name of the per-CPU bridge artifact, e.g. `thegn-musl-arm64`.
fn bridge_artifact_name(arch: Arch) -> String {
    format!("thegn-musl-{arch}")
}

/// A local bridge artifact together with the exact bytes whose ELF header was
/// checked. Install `data`; never reopen `path`, which may have been replaced.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BridgeArtifact {
    pub(crate) path: PathBuf,
    pub(crate) data: Vec<u8>,
}

/// Pick the artifact for `arch` from the explicit path, then `thegn-musl-<arch>`,
/// then the unsuffixed `thegn-musl` in `dir`. Only the ELF header decides which
/// CPU a file is for; a file without a supported one is never picked.
fn bridge_binary_in(
    explicit: Option<&Path>,
    dir: Option<&Path>,
    arch: Arch,
) -> Option<BridgeArtifact> {
    let adjacent = dir
        .into_iter()
        .flat_map(|dir| [dir.join(bridge_artifact_name(arch)), dir.join("thegn-musl")]);
    explicit
        .map(Path::to_path_buf)
        .into_iter()
        .chain(adjacent)
        .find_map(|path| match read_bridge_for(&path, arch) {
            Ok(data) => data.map(|data| BridgeArtifact { path, data }),
            Err(error) => {
                thegn_core::msg::warn(&format!(
                    "bridge binary unreadable ({}): {error}",
                    path.display()
                ));
                None
            }
        })
}

/// The whole file at `path` when its ELF header is for `arch`. The header is
/// checked in the returned buffer, through one open handle.
fn read_bridge_for(path: &Path, arch: Arch) -> io::Result<Option<Vec<u8>>> {
    if !path.is_file() {
        return Ok(None);
    }
    let mut file = std::fs::File::open(path)?;
    let mut data = Vec::new();
    Read::by_ref(&mut file)
        .take(ELF64_HEADER_LEN as u64)
        .read_to_end(&mut data)?;
    if elf_machine(&data) != Some(elf_machine_of(arch)) {
        return Ok(None);
    }
    file.read_to_end(&mut data)?;
    Ok(Some(data))
}

const ELF64_HEADER_LEN: usize = 64;

/// The ELF `e_machine` value of `arch`.
fn elf_machine_of(arch: Arch) -> u16 {
    match arch {
        Arch::Amd64 => 0x3e,
        Arch::Arm64 => 0xb7,
    }
}

/// `e_machine` of a complete 64-bit little-endian ELF header (both supported
/// CPUs use one), or `None` when the bytes are anything else.
fn elf_machine(header: &[u8]) -> Option<u16> {
    (header.len() >= ELF64_HEADER_LEN && header.starts_with(b"\x7fELF\x02\x01"))
        .then(|| u16::from_le_bytes([header[18], header[19]]))
}

/// `(env name, sandbox id)`.
type SandboxKey = (String, String);
type ArchProbe = Arc<OnceLock<Result<Arch, String>>>;

/// CPU probes now running. An answer is shared only with callers that overlap
/// the probe: a sandbox can be replaced under the same id by a machine with
/// another CPU, and learning which instance is live costs a remote call too.
static ARCH_PROBES: Mutex<BTreeMap<SandboxKey, ArchProbe>> = Mutex::new(BTreeMap::new());

/// Sandboxes whose bridge is currently missing, with the CPU it is missing for
/// (`None`: no local artifact at all). Each such state is reported once.
static MISSING_BRIDGES: Mutex<BTreeMap<SandboxKey, Option<Arch>>> = Mutex::new(BTreeMap::new());

/// The bridge artifact for one sandbox, or `None` (with the reason logged) when
/// nothing suitable can be pushed. `probe` runs `arch_probe_argv` in the
/// sandbox and returns its exit code and output.
pub(crate) fn bridge_for_sandbox(
    env_name: &str,
    id: &str,
    probe: impl FnOnce() -> anyhow::Result<(i32, String)>,
) -> Option<BridgeArtifact> {
    let (explicit, dir) = bridge_sources();
    bridge_for_sandbox_in(
        explicit.as_deref(),
        dir.as_deref(),
        env_name,
        id,
        probe,
        thegn_core::msg::warn,
    )
}

/// `bridge_for_sandbox` with the artifact locations and warning sink given.
pub(crate) fn bridge_for_sandbox_in(
    explicit: Option<&Path>,
    dir: Option<&Path>,
    env_name: &str,
    id: &str,
    probe: impl FnOnce() -> anyhow::Result<(i32, String)>,
    warn: impl Fn(&str),
) -> Option<BridgeArtifact> {
    let key = (env_name.to_string(), id.to_string());
    // Nothing to push to any CPU: don't touch the sandbox to find that out.
    let arch = if any_bridge_in(explicit, dir).is_none() {
        None
    } else {
        match remote_arch(&key, probe) {
            Ok(arch) => Some(arch),
            Err(error) => {
                warn(&format!(
                    "resident bridge skipped for {id}: could not tell its CPU: {error:#}"
                ));
                return None;
            }
        }
    };
    let artifact = arch.and_then(|arch| bridge_binary_in(explicit, dir, arch));
    let newly_missing = {
        let mut missing = MISSING_BRIDGES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if artifact.is_some() {
            missing.remove(&key);
            false
        } else {
            missing.insert(key, arch) != Some(arch)
        }
    };
    if newly_missing {
        warn(&match arch {
            Some(arch) => bridge_arch_missing_message(id, arch),
            None => format!("resident bridge skipped for {id}: {BRIDGE_MISSING_HINT}"),
        });
    }
    artifact
}

/// The sandbox's CPU. Simultaneous callers for one sandbox share a single probe;
/// a later caller probes again.
fn remote_arch(
    key: &SandboxKey,
    probe: impl FnOnce() -> anyhow::Result<(i32, String)>,
) -> anyhow::Result<Arch> {
    let cell = {
        let mut probes = ARCH_PROBES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(probes.entry(key.clone()).or_default())
    };
    let answer = cell
        .get_or_init(|| {
            probe()
                .and_then(|(code, output)| parse_remote_arch(code, &output))
                .map_err(|error| format!("{error:#}"))
        })
        .clone();
    let mut probes = ARCH_PROBES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if probes
        .get(key)
        .is_some_and(|current| Arc::ptr_eq(current, &cell))
    {
        probes.remove(key);
    }
    answer.map_err(anyhow::Error::msg)
}

const ARCH_PRE: &str = "<<THEGN_ARCH:";
const ARCH_POST: &str = ":THEGN_ARCH>>";

/// The command that reports the sandbox's CPU. The answer is tagged because the
/// captured output can also carry a login banner and, over ssh, stderr.
pub(crate) fn arch_probe_argv() -> Vec<String> {
    vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        format!("m=$(uname -m) && printf '{ARCH_PRE}%s{ARCH_POST}\\n' \"$m\""),
    ]
}

/// Read an `arch_probe_argv` run: exactly one tagged answer, naming a
/// supported CPU. Everything outside the tags is ignored.
fn parse_remote_arch(code: i32, output: &str) -> anyhow::Result<Arch> {
    anyhow::ensure!(code == 0, "`uname -m` exited {code}");
    let mut answers = output.split(ARCH_PRE).skip(1);
    let (Some(rest), None) = (answers.next(), answers.next()) else {
        anyhow::bail!("`uname -m` gave no single answer");
    };
    let Some((answer, _)) = rest.split_once(ARCH_POST) else {
        anyhow::bail!("`uname -m` gave a truncated answer");
    };
    Arch::parse_uname(answer)
        .ok_or_else(|| anyhow::anyhow!("unsupported `uname -m` answer {answer:?}"))
}

fn bridge_arch_missing_message(id: &str, arch: Arch) -> String {
    format!(
        "resident bridge skipped for {id}: the sandbox is {arch} and there is no {arch} bridge; \
         place a static {arch} linux-musl thegn next to the thegn executable as `{}`, or point \
         THEGN_BRIDGE_BINARY at one",
        bridge_artifact_name(arch)
    )
}

/// Read-only report of a local bridge candidate, whatever its CPU. With several
/// artifacts present, a given sandbox may get a different one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalBridgeReport {
    Absent,
    Unreadable {
        path: std::path::PathBuf,
        error: String,
    },
    Present {
        path: std::path::PathBuf,
        bytes: u64,
        bridge: ResidentBridge,
    },
}

impl LocalBridgeReport {
    pub(crate) fn probe() -> Self {
        Self::for_path(bridge_binary_path().as_deref())
    }

    pub(crate) fn for_path(path: Option<&std::path::Path>) -> Self {
        let Some(path) = path else {
            return Self::Absent;
        };
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) => {
                return Self::Unreadable {
                    path: path.to_path_buf(),
                    error: format!("{error}"),
                };
            }
        };
        let mut hasher = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        let mut bytes = 0_u64;
        loop {
            let read = match read_retrying(&mut file, &mut buffer) {
                Ok(read) => read,
                Err(error) => {
                    return Self::Unreadable {
                        path: path.to_path_buf(),
                        error: format!("{error}"),
                    };
                }
            };
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            bytes += read as u64;
        }
        let digest = thegn_core::util::hex_lower(hasher.finalize());
        Self::Present {
            path: path.to_path_buf(),
            bytes,
            bridge: ResidentBridge::from_digest(&digest).expect("SHA-256 digest is lowercase hex"),
        }
    }

    pub(crate) fn json(&self) -> serde_json::Value {
        match self {
            Self::Absent => serde_json::json!({
                "state": "absent",
                "path": null,
                "sha256": null,
                "bytes": null,
                "resident_path": null,
                "error": null,
            }),
            Self::Unreadable { path, error } => serde_json::json!({
                "state": "unreadable",
                "path": path.display().to_string(),
                "sha256": null,
                "bytes": null,
                "resident_path": null,
                "error": error,
            }),
            Self::Present {
                path,
                bytes,
                bridge,
            } => serde_json::json!({
                "state": "present",
                "path": path.display().to_string(),
                "sha256": bridge.sha256(),
                "bytes": bytes,
                "resident_path": bridge.path(),
                "error": null,
            }),
        }
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        let mut lines = vec!["Provider bridge (local artifact)".to_string()];
        match self {
            Self::Absent => lines.push(format!("  artifact      none ({BRIDGE_MISSING_HINT})")),
            Self::Unreadable { path, error } => lines.push(format!(
                "  artifact      {} (unreadable: {error})",
                path.display()
            )),
            Self::Present {
                path,
                bytes,
                bridge,
            } => {
                lines.push(format!(
                    "  artifact      {} ({bytes} bytes)",
                    path.display()
                ));
                lines.push(format!("  sha256        {}", bridge.sha256()));
                lines.push(format!(
                    "  resident      {} (re-verified before every launch)",
                    bridge.path()
                ));
            }
        }
        lines
    }
}

fn read_retrying(reader: &mut impl Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match Read::read(reader, buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

/// The env selection a resident-bridge connect resolves: the worktree's own pin, else its workspace's default, keyed
/// by the DB-recorded repo root (falling back to `fallback_repo_root` when none is recorded). `Err` = a read failed.
pub(crate) fn bridge_env_selection(
    db: &thegn_core::db::Db,
    worktree: &str,
    fallback_repo_root: &str,
) -> anyhow::Result<Option<String>> {
    use thegn_core::store::WorkspaceStore;

    let root = db
        .repo_root_for(worktree)?
        .filter(|root| !root.is_empty())
        .unwrap_or_else(|| fallback_repo_root.to_string());
    db.effective_env_checked(worktree, &root)
}

/// The program of an ssh transport prefix: the last `/`- or `\`-separated
/// component is exactly `ssh`, or `ssh.exe` in any ASCII case (Windows
/// OpenSSH; Windows file names are case-insensitive).
fn is_ssh_program(program: &str) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or("");
    name == "ssh"
        || (name.len() == 7
            && name.as_bytes()[..3].eq_ignore_ascii_case(b"ssh")
            && name.as_bytes()[3..].eq_ignore_ascii_case(b".exe"))
}

fn ssh_self_bridge(control_prefix: &[String]) -> bool {
    let thegn_self_bridge = (control_prefix.len() == 4
        && matches!(control_prefix[1].as_str(), "vps-ssh" | "machine0-ssh")
        && control_prefix[3] == "--")
        || (control_prefix.len() == 6
            && control_prefix[1] == "vps-ssh"
            && control_prefix[2] == "--provider-env"
            && control_prefix[5] == "--");
    let ssh_program_prefix = control_prefix.len() >= 2 && is_ssh_program(&control_prefix[0]);

    thegn_self_bridge || ssh_program_prefix
}

fn provider_bridge_argv(control_prefix: &[String], bridge: &ResidentBridge) -> Option<Vec<String>> {
    if control_prefix.is_empty() {
        return None;
    }
    let verified = verified_exec_argv(bridge, &["bridge".to_string()]);
    let mut argv = control_prefix.to_vec();
    if ssh_self_bridge(control_prefix) {
        argv.push(thegn_core::util::sh_join(&verified));
    } else {
        argv.extend(verified);
    }
    Some(argv)
}

/// Build the transport command that runs `thegn bridge` *inside* the env for a
/// placement, or `None` when no bridge applies (local / k8s-for-now). Provider
/// launches re-hash the resident bridge before exec; ssh transports (thegn's
/// self-bridges and a configured `ssh`/`ssh.exe` `exec_command`) receive that
/// wrapper as one shell-quoted word. The agent reads framed requests on stdin
/// and writes responses/notifications on stdout.
pub fn bridge_command(placement: &Placement, bridge: Option<&ResidentBridge>) -> Option<Command> {
    match placement {
        Placement::Ssh(t) => {
            // ssh <ctrlmaster opts> <host> -- thegn bridge (remote has thegn).
            let mut argv = t.ssh_base(true);
            argv.push(t.host.clone());
            // `--` ends ssh option parsing, as `SshPlacement::control_wrap` does
            // for every other control-plane call.
            argv.push("--".to_string());
            argv.push("thegn bridge".to_string());
            Some(argv_command(&argv))
        }
        Placement::Provider(p) => {
            let bridge = bridge?;
            provider_bridge_argv(&p.control_prefix, bridge).map(|argv| argv_command(&argv))
        }
        Placement::Local | Placement::K8s(_) | Placement::AgentOnly { .. } => None,
    }
}

fn argv_command(argv: &[String]) -> Command {
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]);
    thegn_core::secret_env::hand_to_self_bridge(&mut c);
    c
}

/// Open the resident bridge over a provider's native exec API and build a
/// [`BridgeClient`] on its [`ExecSession`] channels. The session's driver task
/// runs on `rt` (the host runtime) and outlives this call, so the bridge stays
/// live; it ends when the client (and thus the `ControlWriter`) drops.
fn open_bridge_native(
    provider: &Provider,
    sandbox_id: &str,
    bridge: &ResidentBridge,
    rt: &tokio::runtime::Handle,
) -> anyhow::Result<BridgeClient> {
    let spec = ExecSpec {
        argv: verified_exec_argv(bridge, &["bridge".to_string()]),
        tty: false,
        cols: 0,
        rows: 0,
        env: Vec::new(),
        cwd: None,
    };
    // block_on is valid here: callers run on a `spawn_blocking` thread (not a
    // runtime worker), and `open_exec`'s driver `tokio::spawn` lands on `rt`.
    let session = rt.block_on(provider.open_exec(sandbox_id, &spec))?;
    let ExecSession {
        frames, control, ..
    } = session;
    Ok(BridgeClient::new(
        FramesReader::new(frames),
        ControlWriter { tx: control },
    )?)
}

/// Adapts an [`ExecSession`]'s stdout frames into a blocking [`Read`] for the
/// `BridgeClient` reader thread. `Exit(0)` is EOF; nonzero exits and a closed
/// channel without an exit status are read errors.
/// Uses `blocking_recv` — only sound off a runtime worker (the bridge reader is
/// a dedicated std::thread, which satisfies that).
struct FramesReader {
    rx: tokio::sync::mpsc::Receiver<ExecFrame>,
    buf: Vec<u8>,
    pos: usize,
    done: bool,
}

impl FramesReader {
    fn new(rx: tokio::sync::mpsc::Receiver<ExecFrame>) -> Self {
        FramesReader {
            rx,
            buf: Vec::new(),
            pos: 0,
            done: false,
        }
    }
}

impl Read for FramesReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        // `blocking_recv` panics inside the tokio runtime; this adapter is only
        // ever driven by the dedicated `bridge-reader` std thread (no runtime
        // context). Lock that invariant in so a future rewiring can't regress it.
        debug_assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "FramesReader::read must run off the tokio runtime",
        );
        loop {
            if self.pos < self.buf.len() {
                let n = (self.buf.len() - self.pos).min(out.len());
                out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            if self.done {
                return Ok(0);
            }
            match self.rx.blocking_recv() {
                Some(ExecFrame::Stdout(d)) => {
                    self.buf = d;
                    self.pos = 0;
                }
                Some(ExecFrame::Exit(0)) => {
                    self.done = true;
                    return Ok(0);
                }
                Some(ExecFrame::Exit(code)) => {
                    self.done = true;
                    return Err(io::Error::other(format!(
                        "bridge exited with status {code}"
                    )));
                }
                None => {
                    self.done = true;
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "bridge stream ended without an exit status",
                    ));
                }
            }
        }
    }
}

/// Adapts blocking [`Write`] into an [`ExecSession`]'s stdin control channel.
/// Uses the **non-blocking** `try_send`, so it is sound on ANY thread — the main
/// event loop, a runtime worker, `spawn_blocking`, or a plain std thread. That
/// matters because `BridgeClient::call` drives this `write` on whatever thread
/// issued the git/`exec` op, and several of those are inside the tokio runtime
/// (where `blocking_send` would panic with "Cannot block ... within a runtime").
/// Each `BridgeClient::call` writes one framed request in a single `write_all`,
/// so one `write` == one whole frame == one channel item (never a partial frame).
struct ControlWriter {
    tx: tokio::sync::mpsc::Sender<ExecControl>,
}

impl Write for ControlWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        use tokio::sync::mpsc::error::TrySendError;
        match self.tx.try_send(ExecControl::Stdin(data.to_vec())) {
            Ok(()) => Ok(data.len()),
            // Full ⇒ fast-fail: `BridgeClient::call` bails on a write error, so the op
            // errors out and retries next refresh rather than eating the 120s response
            // timeout. The control channel is bounded (256); with the id-correlated,
            // ~synchronous-per-connection protocol and small git payloads, Full is
            // unreachable in practice, but degrade cleanly if it ever isn't.
            Err(TrySendError::Full(_)) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "bridge control channel full",
            )),
            Err(TrySendError::Closed(_)) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "exec session closed",
            )),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use thegn_core::placement::{ProviderPlacement, SshPlacement, TransportKind};

    fn loopback_client() -> Arc<BridgeClient> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((sock, _)) = listener.accept() {
                bridge::serve(sock.try_clone().unwrap(), sock);
            }
        });
        let sock = TcpStream::connect(addr).unwrap();
        Arc::new(BridgeClient::new(sock.try_clone().unwrap(), sock).unwrap())
    }

    #[test]
    fn exec_session_adapter_roundtrips_and_eofs() {
        // The ExecSession→Read/Write adapter the native bridge transport uses.
        let (frames_tx, frames_rx) = tokio::sync::mpsc::channel::<ExecFrame>(8);
        let (control_tx, mut control_rx) = tokio::sync::mpsc::channel::<ExecControl>(8);
        let mut reader = FramesReader::new(frames_rx);
        let mut writer = ControlWriter { tx: control_tx };

        // Write side: bytes become an ExecControl::Stdin.
        writer.write_all(b"ping").unwrap();
        assert_eq!(
            control_rx.blocking_recv(),
            Some(ExecControl::Stdin(b"ping".to_vec()))
        );

        // Read side: stdout frames stream out across buffer boundaries, Exit ⇒ EOF.
        frames_tx
            .blocking_send(ExecFrame::Stdout(b"ab".to_vec()))
            .unwrap();
        frames_tx
            .blocking_send(ExecFrame::Stdout(b"cd".to_vec()))
            .unwrap();
        frames_tx.blocking_send(ExecFrame::Exit(0)).unwrap();
        let mut out = Vec::new();
        let mut tmp = [0u8; 3];
        loop {
            let n = reader.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&tmp[..n]);
        }
        assert_eq!(out, b"abcd");
    }

    #[test]
    fn frames_reader_reports_a_nonzero_exit_as_an_error() {
        let (frames_tx, frames_rx) = tokio::sync::mpsc::channel::<ExecFrame>(8);
        let mut reader = FramesReader::new(frames_rx);

        frames_tx
            .blocking_send(ExecFrame::Stdout(b"ab".to_vec()))
            .unwrap();
        frames_tx.blocking_send(ExecFrame::Exit(3)).unwrap();
        let mut out = [0u8; 8];
        assert_eq!(reader.read(&mut out).unwrap(), 2);
        assert_eq!(&out[..2], b"ab");
        let error = reader.read(&mut out).unwrap_err();
        assert!(error.to_string().contains("status 3"));
        assert_eq!(reader.read(&mut out).unwrap(), 0);
    }

    #[test]
    fn frames_reader_reports_a_dropped_stream_as_unexpected_eof() {
        let (frames_tx, frames_rx) = tokio::sync::mpsc::channel::<ExecFrame>(8);
        let mut reader = FramesReader::new(frames_rx);

        frames_tx
            .blocking_send(ExecFrame::Stdout(b"x".to_vec()))
            .unwrap();
        drop(frames_tx);
        let mut out = [0u8; 8];
        assert_eq!(reader.read(&mut out).unwrap(), 1);
        assert_eq!(&out[..1], b"x");
        let error = reader.read(&mut out).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn control_writer_write_is_panic_free_inside_runtime() {
        // Regression: git-over-bridge routes through `ControlWriter::write` on
        // whatever thread issued the op — often a runtime worker or the main
        // thread. `blocking_send` panicked there ("Cannot block ... within a
        // runtime"); `try_send` must not. Write from INSIDE a runtime worker and
        // assert both no-panic and that the bytes still reach the control channel.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ExecControl>(8);
        let got = rt.block_on(async move {
            tokio::spawn(async move {
                let mut w = ControlWriter { tx };
                w.write_all(b"hi").unwrap(); // pre-fix: PANIC; post-fix: Ok
            })
            .await
            .unwrap();
            rx.recv().await
        });
        assert_eq!(got, Some(ExecControl::Stdin(b"hi".to_vec())));
    }

    #[test]
    fn bridge_command_per_placement() {
        // ssh: ssh … host -- "thegn bridge"
        let ssh = Placement::Ssh(SshPlacement::plain(
            "user@box".into(),
            22,
            false,
            TransportKind::Ssh,
        ));
        let c = bridge_command(&ssh, None).expect("ssh cmd");
        assert_eq!(c.get_program(), "ssh");
        let args: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &args[args.len() - 3..],
            ["user@box", "--", "thegn bridge"],
            "the remote command follows `--` after the host"
        );

        // provider: control_prefix + remote thegn + bridge
        let prov = Placement::Provider(ProviderPlacement {
            provider: "sprites".into(),
            id: "s1".into(),
            interactive_prefix: vec![],
            control_prefix: vec![
                "sprite".into(),
                "exec".into(),
                "-s".into(),
                "s1".into(),
                "--".into(),
            ],
            up_command: vec![],
            down_command: vec![],
        });
        let bridge = resident_bridge_for(b"provider bridge");
        let c = bridge_command(&prov, Some(&bridge)).expect("provider cmd");
        assert_eq!(c.get_program(), "sprite");
        let args: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.last().unwrap(), "bridge");
        assert!(args.iter().any(|arg| arg == bridge.path()));

        // local: no bridge
        assert!(bridge_command(&Placement::Local, None).is_none());
    }

    #[test]
    fn resident_bridge_path_is_content_addressed_outside_the_worktree() {
        let bridge = resident_bridge_for(b"abc");
        assert_eq!(
            bridge.sha256(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            bridge.path(),
            "/var/tmp/thegn-bridge/ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad/thegn"
        );
        assert!(!bridge.path().starts_with("/workspace"));
        assert_ne!(bridge.path(), resident_bridge_for(b"different").path());
        assert_eq!(
            resident_bridge_dir(&bridge),
            format!("{BRIDGE_ROOT}/{}", bridge.sha256())
        );
    }

    /// A 64-byte ELF header for `machine`, enough for the CPU check.
    fn elf_header(machine: u16) -> Vec<u8> {
        let mut header = vec![0_u8; ELF64_HEADER_LEN];
        header[..6].copy_from_slice(b"\x7fELF\x02\x01");
        header[18..20].copy_from_slice(&machine.to_le_bytes());
        header
    }

    fn picked(explicit: Option<&Path>, dir: &Path, arch: Arch) -> Option<PathBuf> {
        bridge_binary_in(explicit, Some(dir), arch).map(|artifact| artifact.path)
    }

    /// A probe run answering `machine`.
    fn answers(machine: &str) -> anyhow::Result<(i32, String)> {
        Ok((0, format!("{ARCH_PRE}{machine}{ARCH_POST}\n")))
    }

    #[test]
    fn aarch64_gets_the_arm64_artifact_or_no_bridge() {
        let arm = Arch::parse_uname("aarch64").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let x86 = dir.path().join("thegn-musl");
        std::fs::write(&x86, elf_header(0x3e)).unwrap();

        // Only the x86_64 file: no bridge for ARM, still the bridge for x86_64.
        assert_eq!(picked(None, dir.path(), arm), None);
        assert_eq!(picked(None, dir.path(), Arch::Amd64), Some(x86.clone()));

        let arm_path = dir.path().join("thegn-musl-arm64");
        std::fs::write(&arm_path, elf_header(0xb7)).unwrap();
        assert_eq!(picked(None, dir.path(), arm), Some(arm_path));
        assert_eq!(picked(None, dir.path(), Arch::Amd64), Some(x86));
    }

    #[test]
    fn the_elf_header_outranks_the_artifact_name() {
        let dir = tempfile::tempdir().unwrap();
        let explicit = dir.path().join("override");
        let unsuffixed = dir.path().join("thegn-musl");
        let pick = |arch| picked(Some(&explicit), dir.path(), arch);

        // The nix wrapper always sets the override, to an x86_64 build.
        std::fs::write(&explicit, elf_header(0x3e)).unwrap();
        assert_eq!(pick(Arch::Amd64), Some(explicit.clone()));
        assert_eq!(pick(Arch::Arm64), None);

        // An ARM override serves ARM and leaves x86_64 to the adjacent file.
        std::fs::write(&explicit, elf_header(0xb7)).unwrap();
        std::fs::write(&unsuffixed, elf_header(0x3e)).unwrap();
        assert_eq!(pick(Arch::Arm64), Some(explicit.clone()));
        assert_eq!(pick(Arch::Amd64), Some(unsuffixed));

        // A mislabelled artifact is refused.
        let suffixed = dir.path().join("thegn-musl-arm64");
        std::fs::write(&suffixed, elf_header(0x3e)).unwrap();
        assert_eq!(picked(None, dir.path(), Arch::Arm64), None);
    }

    #[test]
    fn a_file_without_a_supported_elf_header_is_never_picked() {
        let dir = tempfile::tempdir().unwrap();
        let suffixed = dir.path().join("thegn-musl-arm64");
        // A big-endian PowerPC binary.
        let mut big_endian = elf_header(0);
        big_endian[5] = 2;
        big_endian[18..20].copy_from_slice(&0x15_u16.to_be_bytes());
        // Right machine value, wrong byte order or class.
        let mut arm_big_endian = elf_header(0xb7);
        arm_big_endian[5] = 2;
        let mut arm_32_bit_class = elf_header(0xb7);
        arm_32_bit_class[4] = 1;
        let mut truncated = elf_header(0xb7);
        truncated.truncate(ELF64_HEADER_LEN - 1);
        for (what, bytes) in [
            ("script", b"script".to_vec()),
            ("empty", Vec::new()),
            ("big-endian PowerPC", big_endian),
            ("big-endian ARM", arm_big_endian),
            ("32-bit class", arm_32_bit_class),
            ("truncated", truncated),
            ("riscv64", elf_header(0xf3)),
        ] {
            std::fs::write(&suffixed, bytes).unwrap();
            for arch in [Arch::Arm64, Arch::Amd64] {
                assert_eq!(picked(Some(&suffixed), dir.path(), arch), None, "{what}");
            }
        }
    }

    #[test]
    fn the_checked_bytes_are_the_bytes_to_push() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn-musl-arm64");
        let mut arm = elf_header(0xb7);
        arm.extend_from_slice(b"program text");
        std::fs::write(&path, &arm).unwrap();

        let artifact = bridge_binary_in(None, Some(dir.path()), Arch::Arm64).unwrap();
        // Replacing the file after the check does not change what is installed.
        std::fs::write(&path, elf_header(0x3e)).unwrap();
        assert_eq!(artifact.path, path);
        assert_eq!(artifact.data, arm);
    }

    #[test]
    fn only_a_single_tagged_supported_cpu_is_accepted() {
        let tagged = |machine: &str| answers(machine).unwrap().1;
        let parse = |output: &str| parse_remote_arch(0, output).ok();

        assert_eq!(parse(&tagged("aarch64")), Some(Arch::Arm64));
        assert_eq!(
            parse(&format!("Welcome\r\n{}", tagged("x86_64"))),
            Some(Arch::Amd64)
        );
        // An unsupported answer after a banner line that names a known CPU.
        assert_eq!(parse(&format!("x86_64\n{}", tagged("riscv64"))), None);
        // A stderr line naming another CPU after the answer.
        assert_eq!(
            parse(&format!("{}x86_64\n", tagged("aarch64"))),
            Some(Arch::Arm64)
        );
        assert_eq!(parse("x86_64\n"), None);
        assert_eq!(parse(&format!("{ARCH_PRE}x86_64")), None);
        assert_eq!(
            parse(&format!("{}{}", tagged("aarch64"), tagged("x86_64"))),
            None
        );
        assert!(parse_remote_arch(127, &tagged("x86_64")).is_err());
    }

    #[test]
    fn the_probe_command_prints_the_tagged_answer() {
        let argv = arch_probe_argv();
        assert_eq!(&argv[..2], ["/bin/sh", "-c"]);
        assert_eq!(
            argv[2],
            r#"m=$(uname -m) && printf '<<THEGN_ARCH:%s:THEGN_ARCH>>\n' "$m""#
        );
    }

    #[test]
    fn a_same_name_replacement_gets_its_own_cpu_answer() {
        let dir = tempfile::tempdir().unwrap();
        let x86 = dir.path().join("thegn-musl");
        let arm = dir.path().join("thegn-musl-arm64");
        std::fs::write(&x86, elf_header(0x3e)).unwrap();
        std::fs::write(&arm, elf_header(0xb7)).unwrap();
        let pick = |machine: &str| {
            bridge_for_sandbox_in(
                None,
                Some(dir.path()),
                "the-4707-replaced",
                "box",
                || answers(machine),
                |message| panic!("unexpected warning: {message}"),
            )
            .map(|artifact| artifact.path)
        };
        assert_eq!(pick("x86_64"), Some(x86));
        assert_eq!(pick("aarch64"), Some(arm));
    }

    #[test]
    fn simultaneous_lookups_share_one_probe() {
        let key: SandboxKey = ("the-4707-concurrent".into(), "box".into());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let key = &key;
            let first = scope.spawn(move || {
                remote_arch(key, || {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    answers("aarch64")
                })
            });
            started_rx.recv().unwrap();
            let second = scope.spawn(move || remote_arch(key, || panic!("probed twice")));
            // The map, the first caller and the second caller each hold the cell.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let joined = loop {
                let holders = ARCH_PROBES
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(key)
                    .map_or(0, Arc::strong_count);
                if holders == 3 || std::time::Instant::now() >= deadline {
                    break holders == 3;
                }
                std::thread::yield_now();
            };
            release_tx.send(()).unwrap();
            assert!(joined, "the second lookup never joined the first probe");
            assert_eq!(first.join().unwrap().unwrap(), Arch::Arm64);
            assert_eq!(second.join().unwrap().unwrap(), Arch::Arm64);
        });
    }

    #[test]
    fn a_failed_probe_is_reported_and_retried() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("thegn-musl"), elf_header(0x3e)).unwrap();
        let warnings = std::cell::RefCell::new(Vec::new());
        let lookup = |probe: fn() -> anyhow::Result<(i32, String)>| {
            bridge_for_sandbox_in(
                None,
                Some(dir.path()),
                "the-4707-retry",
                "box",
                probe,
                |message| warnings.borrow_mut().push(message.to_string()),
            )
        };
        assert!(lookup(|| anyhow::bail!("offline")).is_none());
        assert!(warnings.borrow()[0].contains("offline"));
        assert!(lookup(|| answers("x86_64")).is_some());
        assert_eq!(warnings.borrow().len(), 1);
    }

    #[test]
    fn each_missing_bridge_state_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let x86 = dir.path().join("thegn-musl");
        let warnings = std::cell::RefCell::new(Vec::new());
        let lookup = || {
            bridge_for_sandbox_in(
                None,
                Some(dir.path()),
                "the-4707-missing",
                "box",
                || answers("x86_64"),
                |message| warnings.borrow_mut().push(message.to_string()),
            )
            .is_some()
        };
        // No local artifact at all.
        assert!(!lookup());
        assert!(!lookup());
        assert_eq!(warnings.borrow().len(), 1);
        assert!(warnings.borrow()[0].contains("skipped for box"));
        assert!(warnings.borrow()[0].contains(BRIDGE_MISSING_HINT));

        // The last compatible artifact disappears after a selection.
        std::fs::write(&x86, elf_header(0x3e)).unwrap();
        assert!(lookup());
        std::fs::remove_file(&x86).unwrap();
        assert!(!lookup());
        assert!(!lookup());
        assert_eq!(warnings.borrow().len(), 2);

        // Only an incompatible artifact is left: a different state.
        std::fs::write(dir.path().join("thegn-musl-arm64"), elf_header(0xb7)).unwrap();
        assert!(!lookup());
        assert!(!lookup());
        assert_eq!(warnings.borrow().len(), 3);
        assert!(warnings.borrow()[2].contains("`thegn-musl-amd64`"));
    }

    #[test]
    fn missing_arch_message_names_the_cpu_and_the_file_to_add() {
        let message = bridge_arch_missing_message("box-1", Arch::Arm64);
        for needle in [
            "box-1",
            "arm64",
            "`thegn-musl-arm64`",
            "THEGN_BRIDGE_BINARY",
        ] {
            assert!(message.contains(needle), "{needle}: {message}");
        }
    }

    #[test]
    fn local_bridge_report_is_absent_without_an_artifact() {
        let report = LocalBridgeReport::for_path(None);
        assert_eq!(report, LocalBridgeReport::Absent);
        let json = report.json();
        assert_eq!(json["state"], "absent");
        assert!(json["sha256"].is_null());
    }

    #[test]
    fn local_bridge_report_read_retries_interrupted_reads() {
        struct InterruptedOnce(bool);

        impl Read for InterruptedOnce {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if !self.0 {
                    self.0 = true;
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                if buffer.is_empty() {
                    return Ok(0);
                }
                buffer[0] = b'x';
                Ok(1)
            }
        }

        let mut reader = InterruptedOnce(false);
        let mut buffer = [0_u8; 1];
        assert_eq!(read_retrying(&mut reader, &mut buffer).unwrap(), 1);
        assert_eq!(buffer, [b'x']);
    }

    #[test]
    fn local_bridge_report_hashes_the_artifact_like_the_installer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bridge");
        let data: Vec<u8> = (0..200_000).map(|index| (index % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();

        let report = LocalBridgeReport::for_path(Some(&path));
        assert!(matches!(
            report,
            LocalBridgeReport::Present {
                bytes: 200_000,
                ref bridge,
                ..
            } if *bridge == resident_bridge_for(&std::fs::read(&path).unwrap())
        ));
    }

    #[test]
    fn local_bridge_report_names_an_unreadable_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-bridge");
        let report = LocalBridgeReport::for_path(Some(&path));
        assert!(matches!(
            &report,
            LocalBridgeReport::Unreadable { path: reported, error }
                if reported == &path && !error.is_empty()
        ));
        assert_eq!(report.json()["state"], "unreadable");
    }

    #[test]
    fn local_bridge_report_lines_and_json_agree() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bridge");
        std::fs::write(&path, b"bridge bytes").unwrap();
        let report = LocalBridgeReport::for_path(Some(&path));
        let LocalBridgeReport::Present { bridge, .. } = &report else {
            panic!("written artifact should be present");
        };
        let lines = report.lines();
        let json = report.json();

        assert!(lines[3].contains(bridge.path()));
        assert_eq!(json["resident_path"], bridge.path());
        assert_eq!(json["sha256"], bridge.sha256());
    }

    #[test]
    fn resident_bridge_from_digest_rejects_invalid_hex() {
        let invalid_char = "g".repeat(64);
        let uppercase = "A".repeat(64);
        let short = "a".repeat(63);
        for invalid in ["", "abc", &invalid_char, &uppercase, &short] {
            assert!(
                ResidentBridge::from_digest(invalid).is_none(),
                "{invalid:?}"
            );
        }
        let valid = "0123456789abcdef".repeat(4);
        let bridge = ResidentBridge::from_digest(&valid).expect("valid lowercase SHA-256");
        assert_eq!(bridge.sha256(), valid);
        assert_eq!(bridge.path(), format!("{BRIDGE_ROOT}/{valid}/thegn"));
    }

    #[test]
    fn verified_exec_argv_checks_the_digest_before_exec() {
        let bridge = resident_bridge_for(b"abc");
        let args = vec!["bridge-revtunnel".to_string(), "8383".to_string()];
        let argv = verified_exec_argv(&bridge, &args);
        assert_eq!(&argv[..2], &["/bin/sh", "-c"]);
        assert_eq!(
            &argv[3..6],
            &["thegn-bridge", bridge.path(), bridge.sha256()]
        );
        assert_eq!(&argv[6..], args.as_slice());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "exercise the local shell verification wrapper"
    )]
    fn verified_exec_wrapper_refuses_mismatched_bytes() {
        if !std::path::Path::new("/bin/sh").exists() {
            // This host has no local POSIX shell to exercise the wrapper.
            return;
        }
        let probe = std::process::Command::new("sha256sum")
            .arg("--version")
            .output();
        if !probe.is_ok_and(|result| result.status.success()) {
            // This host has no sha256sum implementation for the wrapper.
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("bridge.sh");
        let bytes = b"#!/bin/sh\nprintf '%s\\n' \"$1\"\n";
        std::fs::write(&script, bytes).unwrap();
        let chmod = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "chmod 0700 -- \"$1\"",
                "chmod-bridge",
                script.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(
            chmod.success(),
            "local shell could not mark the bridge executable"
        );
        let bridge = resident_bridge_for(bytes);
        let mut argv = verified_exec_argv(&bridge, &["ok".to_string()]);
        argv[4] = script.to_string_lossy().into_owned();
        let mut command = std::process::Command::new(&argv[0]);
        command.args(&argv[1..]);
        let mut success = command.output().unwrap();
        if success.status.code() == Some(126)
            && !String::from_utf8_lossy(&success.stderr).contains("digest mismatch")
        {
            // A sibling test process can briefly hold the executable open across fork/exec.
            success = command.output().unwrap();
        }
        assert!(success.status.success());
        assert_eq!(success.stdout, b"ok\n");

        let altered = b"#!/bin/sh\nprintf 'evil\\n'\n";
        std::fs::write(&script, altered).unwrap();
        let mut command = std::process::Command::new(&argv[0]);
        command.args(&argv[1..]);
        let refused = command.output().unwrap();
        assert_eq!(refused.status.code(), Some(126));
        assert!(String::from_utf8_lossy(&refused.stderr).contains("digest mismatch"));
    }

    #[test]
    fn bridge_command_provider_requires_a_verified_bridge() {
        let provider = Placement::Provider(ProviderPlacement {
            provider: "sprites".into(),
            id: "s1".into(),
            interactive_prefix: vec![],
            control_prefix: vec!["sprite".into(), "exec".into(), "--".into()],
            up_command: vec![],
            down_command: vec![],
        });
        assert!(bridge_command(&provider, None).is_none());
        let bridge = resident_bridge_for(b"verified");
        let command = bridge_command(&provider, Some(&bridge)).expect("verified provider command");
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|arg| arg == bridge.path()));
        assert_eq!(args.last().map(String::as_str), Some("bridge"));
    }

    #[test]
    fn provider_bridge_argv_wraps_the_helper_in_the_digest_check() {
        let prefix = vec![
            "sprite".to_string(),
            "exec".to_string(),
            "-s".to_string(),
            "s1".to_string(),
            "--".to_string(),
        ];
        let bridge = resident_bridge_for(b"provider bridge");
        let mut expected = prefix.clone();
        expected.extend(verified_exec_argv(&bridge, &["bridge".to_string()]));

        assert_eq!(provider_bridge_argv(&prefix, &bridge), Some(expected));
    }

    #[test]
    fn provider_bridge_argv_quotes_one_word_for_ssh_self_bridges() {
        let bridge = resident_bridge_for(b"provider bridge");
        let verified = verified_exec_argv(&bridge, &["bridge".to_string()]);
        for kind in ["vps-ssh", "machine0-ssh"] {
            let prefix = vec![
                "/opt/thegn".to_string(),
                kind.to_string(),
                "tg-a-1".to_string(),
                "--".to_string(),
            ];
            let argv = provider_bridge_argv(&prefix, &bridge).expect("ssh bridge argv");

            assert_eq!(argv.len(), 5);
            assert_eq!(&argv[..4], prefix.as_slice());
            assert_eq!(argv.last(), Some(&thegn_core::util::sh_join(&verified)));

            if kind == "vps-ssh" {
                let scoped = vec![
                    "/opt/thegn".to_string(),
                    kind.to_string(),
                    "--provider-env".to_string(),
                    "work".to_string(),
                    "tg-a-1".to_string(),
                    "--".to_string(),
                ];
                let scoped_argv = provider_bridge_argv(&scoped, &bridge).expect("scoped ssh argv");
                assert_eq!(scoped_argv.len(), scoped.len() + 1);
                assert_eq!(
                    scoped_argv.last(),
                    Some(&thegn_core::util::sh_join(&verified))
                );
            }
        }
    }

    #[test]
    fn provider_bridge_ssh_exec_command_gets_one_quoted_word() {
        let bridge = resident_bridge_for(b"provider bridge");
        let verified = verified_exec_argv(&bridge, &["bridge".to_string()]);
        let prefixes: [Vec<String>; 3] = [
            vec!["ssh".into(), "box".into(), "--".into()],
            vec![
                "/usr/bin/ssh".into(),
                "-p".into(),
                "2222".into(),
                "u@h".into(),
                "--".into(),
            ],
            vec![
                "ssh".into(),
                "-o".into(),
                "BatchMode=yes".into(),
                "box".into(),
            ],
        ];

        for prefix in prefixes {
            let argv = provider_bridge_argv(&prefix, &bridge).expect("ssh provider argv");

            assert_eq!(argv.len(), prefix.len() + 1);
            assert_eq!(&argv[..prefix.len()], prefix.as_slice());
            assert_eq!(argv.last(), Some(&thegn_core::util::sh_join(&verified)));
        }
    }

    #[test]
    fn provider_bridge_ssh_exec_windows_program_gets_one_quoted_word() {
        let bridge = resident_bridge_for(b"provider bridge");
        let verified = verified_exec_argv(&bridge, &["bridge".to_string()]);
        let prefixes: [Vec<String>; 5] = [
            vec!["ssh.exe".into(), "box".into(), "--".into()],
            vec!["SSH.EXE".into(), "box".into(), "--".into()],
            vec![
                "Ssh.Exe".into(),
                "-p".into(),
                "2222".into(),
                "u@h".into(),
                "--".into(),
            ],
            vec![
                r"C:\Windows\System32\OpenSSH\ssh.exe".into(),
                "box".into(),
                "--".into(),
            ],
            vec!["C:/Program Files/OpenSSH/ssh.exe".into(), "box".into()],
        ];

        for prefix in prefixes {
            let argv = provider_bridge_argv(&prefix, &bridge).expect("Windows ssh provider argv");

            assert_eq!(argv.len(), prefix.len() + 1, "prefix: {prefix:?}");
            assert_eq!(
                &argv[..prefix.len()],
                prefix.as_slice(),
                "prefix: {prefix:?}"
            );
            assert_eq!(
                argv.last(),
                Some(&thegn_core::util::sh_join(&verified)),
                "prefix: {prefix:?}"
            );
        }
    }

    #[test]
    fn provider_bridge_ssh_exec_windows_program_rule() {
        let cases = [
            ("ssh", true),
            ("/usr/bin/ssh", true),
            ("ssh.exe", true),
            ("SSH.EXE", true),
            ("sSh.ExE", true),
            (r"C:\x\ssh.exe", true),
            ("C:/x/ssh.exe", true),
            (r"relative\ssh", true),
            ("SSH", false),
            ("ssh.exe.bak", false),
            ("sshd.exe", false),
            ("ssh.cmd", false),
            ("ssh.bat", false),
            ("autossh.exe", false),
            ("plink.exe", false),
            ("ssh.exe ", false),
            (r"C:\x\ssh.exe\", false),
            ("", false),
            ("ssh-wrapper", false),
            ("sshé.exe", false),
        ];

        for (program, expected) in cases {
            assert_eq!(is_ssh_program(program), expected, "program: {program:?}");
        }
    }

    #[test]
    fn provider_bridge_ssh_exec_windows_lone_program_keeps_separate_args() {
        let prefix = vec!["ssh.exe".to_string()];
        let bridge = resident_bridge_for(b"provider bridge");
        let mut expected = prefix.clone();
        expected.extend(verified_exec_argv(&bridge, &["bridge".to_string()]));

        assert_eq!(provider_bridge_argv(&prefix, &bridge), Some(expected));
    }

    #[test]
    fn provider_bridge_ssh_exec_command_builds_an_ssh_command() {
        let bridge = resident_bridge_for(b"provider bridge");
        let verified = verified_exec_argv(&bridge, &["bridge".to_string()]);
        let provider = Placement::Provider(ProviderPlacement {
            provider: "custom".into(),
            id: "box".into(),
            interactive_prefix: vec![],
            control_prefix: vec!["ssh".into(), "box".into(), "--".into()],
            up_command: vec![],
            down_command: vec![],
        });

        let command = bridge_command(&provider, Some(&bridge)).expect("provider command");
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert_eq!(command.get_program(), std::ffi::OsStr::new("ssh"));
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], "box");
        assert_eq!(args[1], "--");
        assert_eq!(args[2], thegn_core::util::sh_join(&verified));
    }

    #[test]
    // positive control: only a program exactly named ssh is shell-joined.
    fn provider_bridge_ssh_exec_lookalikes_keep_separate_args() {
        let bridge = resident_bridge_for(b"provider bridge");
        let verified = verified_exec_argv(&bridge, &["bridge".to_string()]);
        let prefixes: [Vec<String>; 7] = [
            vec!["daytona".into(), "ssh".into(), "box".into(), "--".into()],
            vec!["autossh".into(), "box".into(), "--".into()],
            vec!["ssh-wrapper".into(), "box".into(), "--".into()],
            vec!["sshpass".into(), "box".into(), "--".into()],
            vec!["/opt/sshd".into(), "box".into()],
            vec![
                "sprite".into(),
                "exec".into(),
                "-s".into(),
                "s1".into(),
                "--".into(),
            ],
            vec!["ssh".into()],
        ];

        for prefix in prefixes {
            let mut expected = prefix.clone();
            expected.extend(verified.clone());

            assert_eq!(provider_bridge_argv(&prefix, &bridge), Some(expected));
        }
    }

    #[test]
    fn provider_bridge_command_refuses_an_empty_control_prefix() {
        let provider = Placement::Provider(ProviderPlacement {
            provider: "sprites".into(),
            id: "s1".into(),
            interactive_prefix: vec![],
            control_prefix: vec![],
            up_command: vec![],
            down_command: vec![],
        });
        let bridge = resident_bridge_for(b"provider bridge");

        assert!(bridge_command(&provider, Some(&bridge)).is_none());
    }

    #[test]
    fn provider_bridge_command_runs_the_digest_wrapper() {
        let provider = Placement::Provider(ProviderPlacement {
            provider: "sprites".into(),
            id: "s1".into(),
            interactive_prefix: vec![],
            control_prefix: vec![
                "sprite".into(),
                "exec".into(),
                "-s".into(),
                "s1".into(),
                "--".into(),
            ],
            up_command: vec![],
            down_command: vec![],
        });
        let bridge = resident_bridge_for(b"provider bridge");
        let command = bridge_command(&provider, Some(&bridge)).expect("provider command");
        let program = command.get_program().to_string_lossy();
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert_eq!(program, "sprite");
        assert!(args.iter().any(|arg| arg == "/bin/sh"));
        assert!(args.iter().any(|arg| arg == "-c"));
        assert!(args.iter().any(|arg| arg == bridge.sha256()));
        assert_eq!(args.last().map(String::as_str), Some("bridge"));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "exercise the shell-quoted provider verification wrapper locally"
    )]
    fn provider_bridge_ssh_word_runs_only_matching_bytes() {
        if !std::path::Path::new("/bin/sh").exists() {
            return;
        }
        let probe = std::process::Command::new("sha256sum")
            .arg("--version")
            .output();
        if !probe.is_ok_and(|result| result.status.success()) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("bridge.sh");
        let bytes = b"#!/bin/sh\nprintf '%s\\n' \"$1\"\n";
        std::fs::write(&script, bytes).unwrap();
        let chmod = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "chmod 0700 -- \"$1\"",
                "chmod-bridge",
                script.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(
            chmod.success(),
            "local shell could not mark the bridge executable"
        );
        let bridge = resident_bridge_for(bytes);
        let mut verified = verified_exec_argv(&bridge, &["ok".to_string()]);
        verified[4] = script.to_string_lossy().into_owned();
        // Positive control for sh_join: the remote login shell re-parses this one word.
        let word = thegn_core::util::sh_join(&verified);
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", word.as_str()]);
        let mut success = command.output().unwrap();
        if success.status.code() == Some(126)
            && !String::from_utf8_lossy(&success.stderr).contains("digest mismatch")
        {
            success = command.output().unwrap();
        }
        assert!(success.status.success());
        assert_eq!(success.stdout, b"ok\n");

        let altered = b"#!/bin/sh\nprintf 'evil\\n'\n";
        std::fs::write(&script, altered).unwrap();
        let refused = command.output().unwrap();
        assert_eq!(refused.status.code(), Some(126));
        assert!(String::from_utf8_lossy(&refused.stderr).contains("digest mismatch"));
    }

    #[test]
    fn connect_registers_routes_and_forwards_then_disconnect() {
        let dir = std::env::temp_dir().join(format!("tg-sup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_string_lossy().into_owned();

        let fired = Arc::new(AtomicUsize::new(0));
        let f2 = fired.clone();
        let sup = BridgeSupervisor::new(Arc::new(move || {
            f2.fetch_add(1, Ordering::SeqCst);
        }));

        // A unique provider loc keyed to this test; client over loopback serve.
        let loc = GitLoc::provider(vec!["sup-test".into(), d.clone()], d.clone());
        sup.connect_client(&loc, &d, &d, loopback_client());

        // Registered → git routes through it.
        assert!(bridge::for_loc(&loc).is_some());
        assert!(sup.is_connected(&loc));

        // A file change fires the fs.watch forwarder → on_event.
        std::thread::sleep(Duration::from_millis(200));
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        let start = Instant::now();
        while fired.load(Ordering::SeqCst) == 0 && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            fired.load(Ordering::SeqCst) > 0,
            "fs.watch never fired on_event"
        );

        sup.disconnect_path(&d);
        assert!(bridge::for_loc(&loc).is_none());
        assert!(!sup.is_connected(&loc));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    /// Regression: a bridge whose agent/transport died stayed in `conns` and
    /// the registry forever, so every git op for the worktree failed with
    /// "bridge connection closed" and `is_connected` blocked any reconnect.
    #[test]
    fn a_bridge_whose_stream_dies_is_unregistered_so_it_can_reconnect() {
        let sup = BridgeSupervisor::new(Arc::new(|| {}));
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().into_owned();
        let loc = GitLoc::provider(vec!["sup-dead-bridge".into(), d.clone()], d.clone());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((sock, _)) = listener.accept() {
                bridge::serve(sock.try_clone().unwrap(), sock);
            }
        });
        let sock = TcpStream::connect(addr).unwrap();
        let transport = sock.try_clone().unwrap();
        let client = Arc::new(BridgeClient::new(sock.try_clone().unwrap(), sock).unwrap());
        sup.connect_client(&loc, &d, &d, client);
        assert!(sup.is_connected(&loc));
        assert!(bridge::for_loc(&loc).is_some());

        // The transport drops underneath the live client (agent died).
        transport.shutdown(std::net::Shutdown::Both).unwrap();
        let start = Instant::now();
        while sup.is_connected(&loc) && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!sup.is_connected(&loc), "the dead bridge stayed registered");
        assert!(bridge::for_loc(&loc).is_none(), "git still routes to it");
        assert!(!sup.inner.paths.lock().unwrap().contains_key(&d));

        // A reconnect registers normally, and a late cleanup for the OLD
        // client must not remove the replacement.
        let replacement = loopback_client();
        sup.connect_client(&loc, &d, &d, replacement.clone());
        assert!(sup.is_connected(&loc));
        sup.inner
            .drop_dead(&bridge::bridge_key(&loc).unwrap(), &loopback_client());
        assert!(
            sup.is_connected(&loc),
            "a stale cleanup dropped the live bridge"
        );
        assert!(bridge::for_loc(&loc).is_some_and(|current| Arc::ptr_eq(&current, &replacement)));
        sup.disconnect_path(&d);
        assert!(!sup.is_connected(&loc));
    }

    /// Regression: death cleanup must not publish the connection as removed
    /// (`is_connected == false`) while the registry or path map still routes
    /// to it. Holding the path lock after the registry entry is gone forces
    /// the old ordering to expose its intermediate state deterministically.
    #[test]
    fn a_dead_bridge_removal_is_not_visible_until_all_registrations_are_cleared() {
        let sup = BridgeSupervisor::new(Arc::new(|| {}));
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().into_owned();
        let loc = GitLoc::provider(vec!["sup-dead-order".into(), d.clone()], d.clone());
        let dead = loopback_client();
        sup.connect_client(&loc, &d, &d, dead.clone());
        let key = bridge::bridge_key(&loc).unwrap();
        assert!(sup.is_connected(&loc));
        assert!(bridge::for_loc(&loc).is_some());

        let paths_guard = sup.inner.paths.lock().unwrap();
        let worker = {
            let sup = sup.clone();
            let key = key.clone();
            let dead = dead.clone();
            std::thread::spawn(move || sup.inner.drop_dead(&key, &dead))
        };
        let start = Instant::now();
        while bridge::for_loc(&loc).is_some() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            bridge::for_loc(&loc).is_none(),
            "death cleanup did not clear the git registry"
        );
        assert!(
            sup.inner.conns.try_lock().is_err(),
            "the dead connection became invisible before path cleanup completed"
        );
        drop(paths_guard);
        worker.join().unwrap();
        assert!(!sup.is_connected(&loc));
        assert!(bridge::for_loc(&loc).is_none());
        assert!(!sup.inner.paths.lock().unwrap().contains_key(&d));
    }

    /// Regression: a close paused after removing its path must keep the
    /// registration lock through cleanup, so a concurrent death cleanup and
    /// reconnect cannot install a replacement that the close then drops.
    #[test]
    fn close_death_and_reconnect_are_serialized_under_the_registration_lock() {
        let sup = BridgeSupervisor::new(Arc::new(|| {}));
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().into_owned();
        let loc = GitLoc::provider(vec!["sup-close-death-race".into(), d.clone()], d.clone());
        let old = loopback_client();
        sup.connect_client(&loc, &d, &d, old.clone());
        let key = bridge::bridge_key(&loc).unwrap();

        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let probe = move || {
            paused_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        };
        let close_sup = sup.clone();
        let close_d = d.clone();
        let close = std::thread::spawn(move || close_sup.disconnect_path_then(&close_d, probe));
        paused_rx.recv().unwrap();

        let death_sup = sup.clone();
        let death_key = key.clone();
        let death_old = old.clone();
        let death = std::thread::spawn(move || {
            death_sup.inner.drop_dead(&death_key, &death_old);
        });
        let replacement = loopback_client();
        let reconnect_sup = sup.clone();
        let reconnect_loc = loc.clone();
        let reconnect_d = d.clone();
        let reconnect_client = replacement.clone();
        let reconnect = std::thread::spawn(move || {
            reconnect_sup.register_client(
                &reconnect_loc,
                &reconnect_d,
                &reconnect_d,
                reconnect_client,
                None,
            );
        });
        assert!(
            sup.inner.connecting.try_lock().is_err(),
            "the close released the registration lock before removing the old connection"
        );
        release_tx.send(()).unwrap();
        close.join().unwrap();
        death.join().unwrap();
        reconnect.join().unwrap();

        assert!(
            sup.is_connected(&loc),
            "the reconnect was removed by the close"
        );
        assert!(
            bridge::for_loc(&loc).is_some_and(|current| Arc::ptr_eq(&current, &replacement)),
            "the closing worktree's cleanup dropped the replacement bridge"
        );
        sup.disconnect_path(&d);
        assert!(!sup.is_connected(&loc));
    }

    #[test]
    fn a_close_during_a_connect_never_registers_the_bridge() {
        let sup = BridgeSupervisor::new(Arc::new(|| {}));
        let d = std::env::temp_dir()
            .join(format!("tg-sup-close-race-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let loc = GitLoc::provider(vec!["sup-close-race".into(), d.clone()], d.clone());

        // Location lookup has completed and the worker is paused during
        // environment preparation, before either transport starts...
        let ticket = sup.begin_connect(&d);
        // ...the worktree is closed meanwhile (nothing is registered yet)...
        sup.disconnect_path(&d);
        // ...and only then does the spawned client come back.
        sup.register_client(&loc, &d, &d, loopback_client(), Some(&ticket));
        drop(ticket);

        assert!(
            !sup.is_connected(&loc),
            "a closed worktree's late bridge was registered"
        );
        assert!(bridge::for_loc(&loc).is_none());
        assert!(!sup.inner.paths.lock().unwrap().contains_key(&d));
        assert!(sup.inner.connecting.lock().unwrap().is_empty());

        // A connect that starts after the close registers normally.
        let ticket = sup.begin_connect(&d);
        sup.register_client(&loc, &d, &d, loopback_client(), Some(&ticket));
        drop(ticket);
        assert!(sup.is_connected(&loc));
        sup.disconnect_path(&d);
        assert!(!sup.is_connected(&loc));
    }

    #[test]
    fn bridge_env_selection_uses_the_workspace_default() {
        use thegn_core::store::WorkspaceStore;

        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace("/x/app", "app", "repo").unwrap();
        db.put_worktree("app/wt", "/x/app", "/wt/a", "tg/a", None, None)
            .unwrap();
        db.set_workspace_env("/x/app", "m0").unwrap();

        assert_eq!(
            bridge_env_selection(&db, "/wt/a", "/elsewhere").unwrap(),
            Some("m0".to_string())
        );
    }

    #[test]
    fn bridge_env_selection_prefers_the_worktree_pin() {
        use thegn_core::store::WorkspaceStore;

        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace("/x/app", "app", "repo").unwrap();
        db.put_worktree("app/wt", "/x/app", "/wt/a", "tg/a", None, None)
            .unwrap();
        db.set_workspace_env("/x/app", "m0").unwrap();
        db.set_worktree_env("/wt/a", "sprites").unwrap();

        assert_eq!(
            bridge_env_selection(&db, "/wt/a", "/elsewhere").unwrap(),
            Some("sprites".to_string())
        );
    }

    #[test]
    fn bridge_env_selection_falls_back_to_the_given_repo_root() {
        use thegn_core::store::WorkspaceStore;

        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace("/x/app", "app", "repo").unwrap();
        db.set_workspace_env("/x/app", "m0").unwrap();

        assert_eq!(
            bridge_env_selection(&db, "/wt/unrecorded", "/x/app").unwrap(),
            Some("m0".to_string())
        );
        assert_eq!(
            bridge_env_selection(&db, "/wt/unrecorded", "/elsewhere").unwrap(),
            None
        );
    }

    #[test]
    fn bridge_env_selection_is_none_without_a_selection() {
        use thegn_core::store::WorkspaceStore;

        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace("/x/app", "app", "repo").unwrap();
        db.put_worktree("app/wt", "/x/app", "/wt/a", "tg/a", None, None)
            .unwrap();

        assert_eq!(
            bridge_env_selection(&db, "/wt/a", "/elsewhere").unwrap(),
            None
        );
    }
}
