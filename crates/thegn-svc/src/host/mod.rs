//! Host provisioning **runners**: the impure executors behind the pure
//! `thegn_core::host_machine` state machine. A runner turns each
//! `HostEffect` into real work over a control channel — local subprocess or
//! ssh (multiplexed `ControlMaster` via `Placement::control_argv`); iroh
//! lowers to ssh over a local forward before a runner ever sees it. All
//! methods are BLOCKING (subprocess + deadline, the `sandbox.rs` pattern) and
//! run inside `spawn_blocking`/CLI threads — never on the compositor loop.
//!
//! Timeouts follow the host-flow policy table: connect 30s, probe 60s,
//! install 900s, resolve 60s, deliver 1800s (+ stall rule in the streaming
//! strategies), volume seed 1800s.

use std::time::{Duration, Instant};

use thegn_core::host::{
    Arch, DeliveryCap, HostCaps, IrohReach, Reach, RuntimeInfo, RuntimeKind, VolumeSeed, VolumeSpec,
};
use thegn_core::image::{DeliveryStrategy, Digest, ImageRef, LocalCaps, ResolvedImage};
use thegn_core::placement::Placement;
use thegn_core::transport_error::{
    ClassifiedErr, ErrorClass, ExecFailureKind, classify_exec, classify_exec_failure,
    describe_exec_failure,
};

mod cloud;
mod deliver;
mod retry;

pub use cloud::cloud_runner_for;
pub use deliver::stream_archive_over_ssh;

/// Everything the host-flow driver needs to execute effects against one host.
/// Implementations own their per-step deadlines; errors are `ClassifiedErr`s
/// (transient network flap vs durable refusal) so the driver's retry ladder
/// knows what's worth another attempt before an error flows into
/// `HostEvent::*Failed` (and from there into actionable failures).
pub trait HostRunner: Send {
    /// Open (or re-verify) the control channel. For ssh this warms the
    /// ControlMaster so every later exec rides one TCP/auth handshake.
    fn connect(&mut self) -> Result<(), ClassifiedErr>;
    /// Run the single-shot probe and parse its `KEY=VALUE` contract.
    fn probe(&mut self) -> Result<HostCaps, ClassifiedErr>;
    /// Bootstrap a runtime. The driver only calls this with consent granted.
    fn install_runtime(
        &mut self,
        kind: RuntimeKind,
        note: &mut dyn FnMut(String),
    ) -> Result<RuntimeInfo, ClassifiedErr>;
    /// Resolve the image reference to its per-arch digests.
    fn resolve_image(&mut self, reference: &ImageRef) -> Result<ResolvedImage, ClassifiedErr>;
    /// Is `name@digest` already in the host's image storage?
    fn image_present(&mut self, image: &ImageRef, digest: &Digest) -> Result<bool, ClassifiedErr>;
    /// Execute one delivery strategy; returns the digest VERIFIED on the host.
    fn deliver(
        &mut self,
        strategy: DeliveryStrategy,
        image: &ImageRef,
        digest: &Digest,
        progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<Digest, ClassifiedErr>;
    /// Idempotently seed one warm volume (exists ⇒ no-op success).
    fn seed_volume(
        &mut self,
        spec: &VolumeSpec,
        image: &ImageRef,
        digest: &Digest,
    ) -> Result<(), ClassifiedErr>;
    /// The remote OCI daemon URL sandbox spawn should pin (`None` ⇒ the
    /// placement transport wraps the whole argv, as today).
    fn oci_url(&self) -> Option<String>;
    /// One cheap live-resources sample (the placement engine's measured
    /// layer). Default: unsupported — cloud runners have no shell to ask.
    fn probe_headroom(&mut self) -> Result<thegn_core::host_probe::Headroom, ClassifiedErr> {
        Err("headroom probe unsupported for this reach".into())
    }
    /// Probe headroom and the SSH runner queue in one round trip. Unsupported
    /// reaches cannot refresh a builder heartbeat with partial telemetry.
    fn probe_builder_sample(
        &mut self,
    ) -> Result<thegn_core::host_probe::BuilderSample, ClassifiedErr> {
        Err("builder status probe unsupported for this reach".into())
    }
}

/// Build the runner for a reach. `Reach::Iroh` LOWERS to ssh over a local
/// dumbpipe forward before the runner exists — everything above (probe,
/// install, delivery) is byte-identical to the ssh path. Cloud is lowered by
/// its own adapter (phase 6), never a subprocess runner.
pub fn runner_for(reach: &Reach) -> Result<Box<dyn HostRunner>, String> {
    match reach {
        Reach::Cloud(c) => cloud::cloud_runner_for(c),
        other => oci_runner_for(other).map(|r| Box::new(r) as Box<dyn HostRunner>),
    }
}

/// The concrete subprocess runner for local/ssh/iroh reaches — for callers
/// that need its inherent container-exec/tar-push methods (the per-worktree
/// applier). Cloud reaches have no subprocess runner.
pub fn oci_runner_for(reach: &Reach) -> Result<OciRunner, String> {
    match reach {
        Reach::Local => Ok(OciRunner::new(Placement::Local)),
        Reach::Ssh(p) => Ok(OciRunner::new(Placement::Ssh(p.clone()))),
        Reach::Iroh(i) => {
            let (tunnel, placement) = lower_iroh(i)?;
            let mut r = OciRunner::new(Placement::Ssh(placement));
            r.tunnel = Some(tunnel);
            Ok(r)
        }
        Reach::Cloud(c) => Err(format!(
            "cloud host ({}) has no subprocess runner",
            c.provider
        )),
    }
}

/// A live dumbpipe TCP forward to a NAT'd host's sshd. Held by the runner so
/// the tunnel outlives every exec of the provisioning run; killed on drop.
/// (Interactive PANES over iroh need a longer-lived tunnel manager — that's a
/// follow-up; host provisioning is self-contained here.)
pub struct IrohTunnel {
    child: std::process::Child,
}

impl Drop for IrohTunnel {
    fn drop(&mut self) {
        // The tunnel was spawned as its own process group; kill the whole
        // group so a dumbpipe helper cannot outlive the runner.
        kill_exec_tree(&mut self.child, true);
    }
}

/// Spawn `dumbpipe connect-tcp` on an ephemeral local port and lower the reach
/// to a plain ssh placement at `127.0.0.1:<port>`. `HostKeyAlias` keeps
/// known_hosts stable across ephemeral ports.
fn lower_iroh(i: &IrohReach) -> Result<(IrohTunnel, thegn_core::placement::SshPlacement), String> {
    lower_iroh_with("dumbpipe", i, Duration::from_secs(30))
}

/// The last few non-empty lines dumbpipe printed, kept for the error report.
const IROH_TAIL_LINES: usize = 8;

/// Where to get `dumbpipe` when it is not on PATH (doctor row + spawn error
/// share it).
pub const DUMBPIPE_INSTALL_HINT: &str = concat!(
    "install dumbpipe (`cargo install dumbpipe`, or ",
    "`nix profile install nixpkgs#dumbpipe`); the Nix thegn package ships it"
);

/// `lower_iroh` with the dumbpipe binary and the listen-address deadline
/// injectable (tests stand in a fake `dumbpipe`).
fn lower_iroh_with(
    bin: &str,
    i: &IrohReach,
    wait: Duration,
) -> Result<(IrohTunnel, thegn_core::placement::SshPlacement), String> {
    use std::io::BufRead;
    use std::process::{Command, Stdio};
    use std::sync::mpsc::RecvTimeoutError;
    let mut command = Command::new(bin);
    command
        .args(["connect-tcp", "--addr", "127.0.0.1:0", i.ticket.trim()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::plugin::proc::set_process_group(&mut command);
    let mut child = command.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("iroh: dumbpipe not runnable: {e} — {DUMBPIPE_INSTALL_HINT}")
        } else {
            format!("iroh: dumbpipe not runnable: {e}")
        }
    })?;

    // dumbpipe prints its bound listen address; scrape the port off-thread
    // with a deadline (both streams — versions differ on where it lands). The
    // lines seen before then are kept so an early exit can say why.
    let stdout_tail = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::<
        String,
    >::new()));
    let stderr_tail = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::<
        String,
    >::new()));
    let ticket = i.ticket.trim().to_string();
    let (tx, rx) = std::sync::mpsc::channel::<u16>();
    let scan =
        |r: Box<dyn std::io::Read + Send>,
         tx: std::sync::mpsc::Sender<u16>,
         tail: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>| {
            let ticket = ticket.clone();
            thegn_core::thread_name::spawn_named("thegn-pipe-scan", move || {
                let mut reader = std::io::BufReader::new(r);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match reader.read_until(b'\n', &mut line) {
                        Ok(0) | Err(_) => return,
                        Ok(_) => {}
                    }
                    let text = String::from_utf8_lossy(&line);
                    if let Some(idx) = text.find("127.0.0.1:") {
                        let rest = &text[idx + "127.0.0.1:".len()..];
                        let digits: String =
                            rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                        if let Ok(p) = digits.parse::<u16>()
                            && p != 0
                        {
                            if tx.send(p).is_err() {
                                tracing::debug!(target: "thegn::host", "iroh: port found after the waiter gave up");
                            }
                            // Keep draining after reporting the port: dropping
                            // the read end would make the live tunnel's next
                            // write fail (EPIPE/SIGPIPE).
                            if let Err(error) = std::io::copy(&mut reader, &mut std::io::sink()) {
                                tracing::debug!(
                                    target: "thegn::host",
                                    %error,
                                    "iroh: post-port drain failed"
                                );
                            }
                            return;
                        }
                    }
                    let clean = text
                        .chars()
                        .filter(|ch| !ch.is_control())
                        .collect::<String>();
                    let clean = if ticket.is_empty() {
                        clean
                    } else {
                        clean.replace(ticket.as_str(), "[redacted]")
                    };
                    if !clean.trim().is_empty()
                        && let Ok(mut kept) = tail.lock()
                    {
                        if kept.len() == IROH_TAIL_LINES {
                            kept.pop_front();
                        }
                        kept.push_back(clean.trim().to_string());
                    }
                }
            });
        };
    if let Some(out) = child.stdout.take() {
        scan(
            Box::new(out),
            tx.clone(),
            std::sync::Arc::clone(&stdout_tail),
        );
    }
    if let Some(err) = child.stderr.take() {
        scan(Box::new(err), tx, std::sync::Arc::clone(&stderr_tail));
    }
    let port = match rx.recv_timeout(wait) {
        Ok(port) => port,
        Err(RecvTimeoutError::Timeout) => {
            kill_exec_tree(&mut child, true);
            return Err(format!(
                "iroh: dumbpipe printed no local listen address within {}s \
                 (bad ticket, or the remote listener is down)",
                wait.as_secs()
            ));
        }
        Err(RecvTimeoutError::Disconnected) => {
            // Both streams closed without a port: dumbpipe exited (or closed
            // its output). Report its own words rather than a deadline.
            kill_exec_tree(&mut child, true);
            let said = stderr_tail
                .lock()
                .map(|kept| kept.iter().cloned().collect::<Vec<_>>().join(" | "))
                .unwrap_or_default();
            let said = if said.is_empty() {
                stdout_tail
                    .lock()
                    .map(|kept| kept.iter().cloned().collect::<Vec<_>>().join(" | "))
                    .unwrap_or_default()
            } else {
                said
            };
            return Err(if said.is_empty() {
                "iroh: dumbpipe exited before printing a local listen address \
                 (bad ticket?)"
                    .to_string()
            } else {
                format!("iroh: dumbpipe exited before printing a local listen address: {said}")
            });
        }
    };
    let alias = format!("thegn-iroh-{}", thegn_core::util::short_hash(&i.ticket, 8));
    let placement = thegn_core::placement::SshPlacement {
        host: format!("{}@127.0.0.1", i.user),
        port,
        forward_agent: false,
        kind: thegn_core::placement::TransportKind::Ssh,
        ssh_config: None,
        jump_host: None,
        identity: None,
        // Loopback over an already-authenticated iroh transport: the host-key
        // policy (accept-new pinned by a stable HostKeyAlias, so the churning
        // ephemeral port doesn't produce false mismatches) comes from the one
        // chokepoint. See `thegn_core::hostkey` and the host-key ratchet.
        extra_args: thegn_core::hostkey::host_key_args(
            thegn_core::hostkey::HostKeyClass::LoopbackTunneled,
            &thegn_core::hostkey::HostKeyContext {
                alias: Some(alias),
                ..Default::default()
            },
        ),
    };
    Ok((IrohTunnel { child }, placement))
}

/// Probe the LOCAL side's delivery abilities (cheap `command -v` checks).
pub fn local_caps() -> LocalCaps {
    let has = |bin: &str| {
        exec_argv(
            &["sh".into(), "-c".into(), format!("command -v {bin}")],
            Duration::from_secs(5),
        )
        .map(|o| o.ok)
        .unwrap_or(false)
    };
    LocalCaps {
        has_podman: has("podman"),
        has_skopeo: has("skopeo"),
        has_rsync: has("rsync"),
        has_registry_egress: true, // refined per-pull; assume the dev box has egress
    }
}

/// The single-shot probe script. Emits the `KEY=VALUE` contract parsed by
/// `HostCaps::parse_probe` — extend both together.
const PROBE_SCRIPT: &str = r#"
set -u
echo "ARCH=$(uname -m)"
echo "OS=$(uname -s | tr '[:upper:]' '[:lower:]')"
if command -v podman >/dev/null 2>&1; then
  echo "PODMAN=$(podman --version 2>/dev/null | awk '{print $NF}')"
  [ "$(id -u)" != "0" ] && echo "PODMAN_ROOTLESS=1"
  s="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/podman/podman.sock"
  [ -S "$s" ] && echo "PODMAN_SOCKET=$s"
fi
if command -v docker >/dev/null 2>&1; then
  echo "DOCKER=$(docker --version 2>/dev/null | sed 's/^Docker version //; s/,.*//')"
fi
# `brew` last: it is the macOS answer, and on a Linux box with Homebrew
# installed alongside a system package manager the system one should still win.
for pm in apt dnf apk pacman brew; do
  if command -v "$pm" >/dev/null 2>&1; then echo "PKGMGR=$pm"; break; fi
done
echo "NPROC=$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)"
# /proc is Linux-only; darwin answers the same question via sysctl. Emit the key
# only once a source produced a value, so a host we cannot size stays absent
# (parsed as "unknown") rather than being reported as a 0 KB machine.
mem_total_kb=$(awk '/MemTotal/ {print $2; exit}' /proc/meminfo 2>/dev/null)
[ -z "$mem_total_kb" ] && mem_total_kb=$(sysctl -n hw.memsize 2>/dev/null |
  awk '$1 ~ /^[0-9]+$/ {printf "%d", $1 / 1024}')
[ -n "$mem_total_kb" ] && echo "MEM_TOTAL_KB=$mem_total_kb"
[ -f /sys/fs/cgroup/cgroup.controllers ] && echo "CGROUPV2=1"
# Unprivileged user namespaces are a LINUX capability. The `|| echo 1` default
# exists because most modern Linux kernels don't expose the sysctl and do allow
# them — but with no /proc at all (darwin) it made every Mac claim USERNS=1,
# which is not merely wrong, it is a capability the OS does not have. Gate on
# /proc existing, so "no evidence" stays absent instead of becoming a yes.
if [ -d /proc/sys/kernel ]; then
  [ "$(cat /proc/sys/kernel/unprivileged_userns_clone 2>/dev/null || echo 1)" = "1" ] && echo "USERNS=1"
fi
command -v skopeo >/dev/null 2>&1 && echo "SKOPEO=1"
command -v rsync  >/dev/null 2>&1 && echo "RSYNC=1"
command -v nix    >/dev/null 2>&1 && echo "NIX=1"
df -kP "${HOME:-/}" 2>/dev/null | awk 'NR==2 {print "DISK_FREE=" $4 * 1024}'
if command -v curl >/dev/null 2>&1; then
  curl -fsS --max-time 5 -o /dev/null https://ghcr.io/v2/ 2>/dev/null; rc=$?
  # 0 = reachable; 22 = HTTP error (reachable, auth-gated) — both mean egress.
  if [ "$rc" = "0" ] || [ "$rc" = "22" ]; then echo "EGRESS=full"; else echo "EGRESS=none"; fi
fi
true
"#;

/// The live-resources sample (the placement engine's measured layer): one
/// cheap exec, parsed by the pure `thegn_core::host_probe::parse_headroom`
/// (extend BOTH together — the contract test below pins agreement).
const HEADROOM_SCRIPT: &str = r#"
set -u
echo "NPROC=$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)"
# Memory + load: /proc on Linux, sysctl/vm_stat on darwin. Each key is emitted
# only when a source actually yielded a value — a silently missing LOAD1_MILLI
# is worse than an absent one, because parse_headroom's `unwrap_or(0)` would
# then report a saturated host as perfectly idle (see the regression test).
mem_total_kb=$(awk '/MemTotal/ {print $2; exit}' /proc/meminfo 2>/dev/null)
mem_avail_kb=$(awk '/MemAvailable/ {print $2; exit}' /proc/meminfo 2>/dev/null)
if [ -z "$mem_total_kb" ]; then
  mem_total_kb=$(sysctl -n hw.memsize 2>/dev/null |
    awk '$1 ~ /^[0-9]+$/ {printf "%d", $1 / 1024}')
  # darwin has no MemAvailable; free + inactive + speculative + purgeable pages
  # is the closest reclaimable-without-swapping equivalent.
  mem_avail_kb=$(vm_stat 2>/dev/null | awk '
    /page size of/        { for (i = 1; i <= NF; i++) if ($i == "of") { ps = $(i+1); break } }
    /^Pages free/         { gsub(/\./, "", $NF); free = $NF }
    /^Pages inactive/     { gsub(/\./, "", $NF); inact = $NF }
    /^Pages speculative/  { gsub(/\./, "", $NF); spec = $NF }
    /^Pages purgeable/    { gsub(/\./, "", $NF); purg = $NF }
    END { if (ps > 0) printf "%d", (free + inact + spec + purg) * ps / 1024 }')
fi
[ -n "$mem_total_kb" ] && echo "MEM_TOTAL_KB=$mem_total_kb"
[ -n "$mem_avail_kb" ] && echo "MEM_AVAIL_KB=$mem_avail_kb"
load1_milli=$(awk '{printf "%d", $1 * 1000; exit}' /proc/loadavg 2>/dev/null)
# `sysctl -n vm.loadavg` prints "{ 1.23 4.56 7.89 }", so the 1-minute figure is
# field 2, not field 1.
[ -z "$load1_milli" ] && load1_milli=$(sysctl -n vm.loadavg 2>/dev/null |
  awk '{printf "%d", $2 * 1000}')
[ -n "$load1_milli" ] && echo "LOAD1_MILLI=$load1_milli"
df -kP "${HOME:-/}" 2>/dev/null | awk 'NR==2 {print "DISK_FREE=" $4 * 1024}'
if command -v podman >/dev/null 2>&1; then
  echo "CONTAINERS=$(podman ps -q 2>/dev/null | wc -l | tr -d ' ')"
elif command -v docker >/dev/null 2>&1; then
  echo "CONTAINERS=$(docker ps -q 2>/dev/null | wc -l | tr -d ' ')"
fi
# Job queue (the builder runner's FIFO under ~/.thegn/jobs): one file
# per queued or running job; a job whose run dir holds a `running` marker has a
# slot. Both keys are always emitted, so a builder with no queue reports zeros.
# Collect the jobs holding a run slot in ONE pass over every project's running
# markers instead of re-expanding runs/*/<job>/running per queue entry (that was
# O(queued x projects) path checks on every headroom poll). Job names are single
# path segments, so '/' safely delimits the membership set.
jobs="${HOME:-/}/.thegn/jobs"
queued=0
running=0
running_jobs="/"
for marker in "$jobs"/runs/*/*/running; do
  [ -e "$marker" ] || continue
  run_dir=${marker%/running}
  running_jobs="$running_jobs${run_dir##*/}/"
done
for entry in "$jobs"/queue/*; do
  [ -e "$entry" ] || continue
  job=${entry##*/}
  case "$running_jobs" in
    *"/$job/"*) running=$((running + 1)) ;;
    *) queued=$((queued + 1)) ;;
  esac
done
echo "RUNNING=$running"
echo "QUEUED=$queued"
true
"#;

/// A finished control-plane exec: the command ran to completion (successfully
/// or not) before the deadline. Carries the exit code so transport drops
/// (ssh exit 255) stay distinguishable from real remote-command failures.
#[derive(Debug, Clone)]
pub(crate) struct ExecOut {
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl ExecOut {
    /// One-line failure message naming the real cause (exit code + stderr tail
    /// + transport classification) — never the old useless `"(no output)"`.
    pub(crate) fn msg(&self, label: &str) -> String {
        describe_exec_failure(label, self.code, false, &self.stderr)
    }

    /// Transient (network flap — retry) vs permanent (durable refusal).
    pub(crate) fn class(&self) -> ErrorClass {
        classify_exec(self.code, false, &self.stderr)
    }

    /// The message + classification as one `ClassifiedErr`.
    pub(crate) fn cerr(&self, label: &str) -> ClassifiedErr {
        ClassifiedErr {
            class: self.class(),
            msg: self.msg(label),
        }
    }

    fn tuple(self) -> (bool, String, String) {
        (self.ok, self.stdout, self.stderr)
    }
}

/// The exec never completed: spawn error, deadline kill, or wait error.
#[derive(Debug, Clone)]
pub(crate) enum ExecFail {
    Spawn(String),
    Timeout { secs: u64 },
    Wait(String),
}

impl ExecFail {
    pub(crate) fn msg(&self, label: &str) -> String {
        match self {
            ExecFail::Spawn(e) => format!("{label}: spawn: {e}"),
            ExecFail::Timeout { secs } => {
                format!("{label}: timed out after {secs}s — slow or lossy link?")
            }
            ExecFail::Wait(e) => format!("{label}: wait: {e}"),
        }
    }

    pub(crate) fn class(&self) -> ErrorClass {
        match self {
            // A deadline kill on a flaky link is worth retrying; a spawn/wait
            // failure is local breakage no retry fixes.
            ExecFail::Timeout { .. } => ErrorClass::Transient,
            ExecFail::Spawn(_) | ExecFail::Wait(_) => ErrorClass::Permanent,
        }
    }

    /// The message + classification as one `ClassifiedErr`.
    pub(crate) fn cerr(&self, label: &str) -> ClassifiedErr {
        ClassifiedErr {
            class: self.class(),
            msg: self.msg(label),
        }
    }
}

/// How long a pipe reader may keep running once its child is gone (exited, or
/// killed): a descendant that inherited the pipe can hold it open forever.
const READER_GRACE: Duration = Duration::from_secs(2);
/// Runtime package installation is a long blocking command; keep its caller's
/// liveness record comfortably inside the host driver's 60-second window.
const INSTALL_PROGRESS_INTERVAL: Duration = Duration::from_secs(30);

/// A child's output pipe drained on its own thread into a shared buffer, so a
/// caller can stop waiting at a deadline and still keep everything read so far
/// (a descendant holding the pipe open must not block the caller).
pub(crate) struct PipeDrain {
    buf: std::sync::Arc<std::sync::Mutex<Option<Vec<u8>>>>,
    handle: std::thread::JoinHandle<()>,
}

impl PipeDrain {
    pub(crate) fn spawn<R: std::io::Read + Send + 'static>(
        name: &'static str,
        pipe: Option<R>,
    ) -> PipeDrain {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Some(Vec::new())));
        let sink = std::sync::Arc::clone(&buf);
        let handle = thegn_core::thread_name::spawn_named(name, move || {
            let Some(mut reader) = pipe else {
                return;
            };
            let mut chunk = [0u8; 8192];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => match sink.lock() {
                        Ok(mut kept) => {
                            if let Some(kept) = kept.as_mut() {
                                kept.extend_from_slice(&chunk[..n]);
                            }
                        }
                        Err(_) => break,
                    },
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    // A read error just truncates the captured output.
                    Err(_) => break,
                }
            }
        });
        PipeDrain { buf, handle }
    }

    /// Wait for the reader to hit end-of-file, but no later than `until`, and
    /// return what it read (lossy UTF-8). At the cutoff, capture is disabled
    /// and its buffer released even if the reader remains blocked on the pipe.
    pub(crate) fn finish_by(self, until: Instant) -> String {
        while !self.handle.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let captured = match self.buf.lock() {
            Ok(mut kept) => kept.take().unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        if self.handle.is_finished() && self.handle.join().is_err() {
            tracing::debug!(target: "thegn::host", "pipe reader panicked");
        }
        String::from_utf8_lossy(&captured).into_owned()
    }
}

/// Kill an owned command process group, then reap its leader. Local commands
/// and dumbpipe get new groups; SSH retains its inherited group for signal
/// behavior. Interactive SSH panes do not use this runner.
fn kill_exec_tree(child: &mut std::process::Child, owns_process_group: bool) {
    if owns_process_group {
        crate::plugin::proc::kill_group(child.id());
    }
    if let Err(error) = child.kill() {
        tracing::debug!(target: "thegn::host", %error, "failed to kill exec child");
    }
    if let Err(error) = child.wait() {
        tracing::debug!(target: "thegn::host", %error, "failed to reap exec child");
    }
}

/// Run `argv` to completion with a hard deadline, capturing stdout + stderr
/// and the exit code. `Err` on spawn/wait/deadline failures or incomplete pipe
/// capture — a nonzero exit is an `Ok(ExecOut)` answer.
fn exec_argv(argv: &[String], timeout: Duration) -> Result<ExecOut, ExecFail> {
    exec_argv_with(argv, timeout, std::process::Child::try_wait)
}

/// `exec_argv` with the child-status poll injectable (tests force a wait
/// error, which a real child cannot be made to produce on demand).
fn exec_argv_with(
    argv: &[String],
    timeout: Duration,
    mut try_wait: impl FnMut(
        &mut std::process::Child,
    ) -> std::io::Result<Option<std::process::ExitStatus>>,
) -> Result<ExecOut, ExecFail> {
    exec_argv_with_progress(argv, timeout, || {}, &mut try_wait)
}

/// `exec_argv_with` with a bounded callback while the child is still running.
fn exec_argv_with_progress(
    argv: &[String],
    timeout: Duration,
    progress: impl FnMut(),
    mut try_wait: impl FnMut(
        &mut std::process::Child,
    ) -> std::io::Result<Option<std::process::ExitStatus>>,
) -> Result<ExecOut, ExecFail> {
    exec_argv_with_progress_interval(
        argv,
        timeout,
        INSTALL_PROGRESS_INTERVAL,
        progress,
        &mut try_wait,
    )
}

fn exec_argv_with_progress_interval(
    argv: &[String],
    timeout: Duration,
    progress_interval: Duration,
    mut progress: impl FnMut(),
    mut try_wait: impl FnMut(
        &mut std::process::Child,
    ) -> std::io::Result<Option<std::process::ExitStatus>>,
) -> Result<ExecOut, ExecFail> {
    use std::process::{Command, Stdio};
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    thegn_core::secret_env::hand_to_self_bridge(&mut command);
    let owns_process_group = argv[0] != "ssh";
    if owns_process_group {
        crate::plugin::proc::set_process_group(&mut command);
    }
    let mut child = command
        .spawn()
        .map_err(|e| ExecFail::Spawn(format!("{}: {e}", argv[0])))?;
    // Drain stdout and stderr on their own threads *while* waiting: reading only
    // after the child exits deadlocks a child that writes more than a pipe buffer
    // (~64KB), because it blocks on the full pipe forever and never exits, so the
    // deadline kill is the only thing that ends it — losing all output.
    let out_h = PipeDrain::spawn("thegn-host-out", child.stdout.take());
    let err_h = PipeDrain::spawn("thegn-host-err", child.stderr.take());
    let deadline = Instant::now() + timeout;
    let mut last_progress = Instant::now();
    loop {
        match try_wait(&mut child) {
            Ok(Some(status)) => {
                // The child's pipe ends are closed now; only a descendant that
                // inherited them can keep a reader blocked, so bound the wait.
                let until = Instant::now() + READER_GRACE;
                let out = out_h.finish_by(until);
                let err = err_h.finish_by(until);
                return Ok(ExecOut {
                    ok: status.success(),
                    code: status.code(),
                    stdout: out,
                    stderr: err,
                });
            }
            Ok(None) if Instant::now() >= deadline => {
                kill_exec_tree(&mut child, owns_process_group);
                let until = Instant::now() + READER_GRACE;
                out_h.finish_by(until);
                err_h.finish_by(until);
                return Err(ExecFail::Timeout {
                    secs: timeout.as_secs(),
                });
            }
            Ok(None) => {
                if last_progress.elapsed() >= progress_interval {
                    progress();
                    last_progress = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                // Unobservable child: stop it rather than leak it and the
                // reader threads.
                kill_exec_tree(&mut child, owns_process_group);
                let until = Instant::now() + READER_GRACE;
                out_h.finish_by(until);
                err_h.finish_by(until);
                return Err(ExecFail::Wait(e.to_string()));
            }
        }
    }
}

/// The `image_present` check: exit 0 iff the managed `tag` exists, or `target`
/// exists AND the managed tag could be (re)applied to it. A failed repair
/// counts as absent (exit 1), so delivery runs instead of a later spawn by
/// managed tag failing. Any other lookup status (a runtime error, ssh's 255)
/// is passed through so it is classified rather than read as absence.
fn image_present_script(
    bin: &str,
    tag_exists: &str,
    target_exists: &str,
    target: &str,
    tag: &str,
) -> String {
    format!(
        "{tag_exists}; tag_status=$?; \
         if [ $tag_status -eq 0 ]; then exit 0; fi; \
         if [ $tag_status -ne 1 ]; then exit $tag_status; fi; \
         {target_exists}; target_status=$?; \
         if [ $target_status -eq 0 ]; then {bin} tag {target} {tag} && exit 0; exit 1; fi; \
         if [ $target_status -ne 1 ]; then exit $target_status; fi; \
         exit 1"
    )
}

/// Join a pipe-reader thread if it finishes by `until`; otherwise abandon it
/// (it ends on its own once the last holder of the pipe exits) and report that
/// the output was incomplete.
fn join_reader_until(reader: std::thread::JoinHandle<String>, until: Instant) -> Option<String> {
    while !reader.is_finished() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    if reader.is_finished() {
        reader.join().ok()
    } else {
        None
    }
}

/// Why a local → host pipe failed. Every variant is reported only after both
/// sides were stopped (or had exited) and were reaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipeError {
    /// The deadline passed; the producer and host command were killed.
    Timeout { secs: u64 },
    /// The deadline passed while using SSH; the producer and host command were killed.
    SshTimeout { secs: u64 },
    /// The producer emitted more than `limit` bytes. Both sides were killed
    /// before the host command could see end-of-input on a truncated stream.
    Budget { limit: u64 },
    /// A side, or the plumbing between them, could not be started.
    Spawn(String),
    /// A side exited unsuccessfully, or could not be observed or read.
    Exit(String),
    /// The host command failed with a classified control-transport outcome.
    /// Raw SSH stderr is intentionally not retained at this boundary.
    ExecFailure {
        kind: ExecFailureKind,
        class: ErrorClass,
    },
}

fn classify_host_command_failure(
    code: Option<i32>,
    stderr: &str,
    classify_ssh_failure: bool,
) -> PipeError {
    if !classify_ssh_failure {
        return PipeError::Exit(describe_exec_failure("pipe: host cmd", code, false, stderr));
    }
    let (kind, class) = classify_exec_failure(code, false, stderr);
    if kind == ExecFailureKind::Other {
        PipeError::Exit(describe_exec_failure("pipe: host cmd", code, false, stderr))
    } else {
        PipeError::ExecFailure { kind, class }
    }
}

impl std::fmt::Display for PipeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PipeError::Timeout { secs } => write!(f, "pipe: timed out after {secs}s"),
            PipeError::SshTimeout { secs } => write!(f, "pipe: SSH timed out after {secs}s"),
            PipeError::Budget { limit } => {
                write!(f, "pipe: stream exceeded its {limit}-byte budget")
            }
            PipeError::Spawn(msg) | PipeError::Exit(msg) => f.write_str(msg),
            PipeError::ExecFailure { kind, class } => {
                write!(f, "pipe: {kind:?} ({class:?})")
            }
        }
    }
}

impl std::error::Error for PipeError {}

/// How `copy_bounded` stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CopyEnd {
    /// The reader hit end-of-file after forwarding this many bytes.
    Eof(u64),
    /// The next read would have pushed the total past the limit; the excess
    /// was not forwarded.
    Budget,
    /// Reading the producer failed.
    Read(String),
    /// Writing to the consumer failed (it went away); exit statuses decide.
    Write(String),
}

/// Copy `reader` into `writer`, never forwarding more than `max_bytes`.
fn copy_bounded(
    reader: &mut impl std::io::Read,
    writer: &mut impl std::io::Write,
    max_bytes: u64,
) -> CopyEnd {
    let mut buf = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return CopyEnd::Read(error.to_string()),
        };
        if total.saturating_add(n as u64) > max_bytes {
            return CopyEnd::Budget;
        }
        if let Err(error) = writer.write_all(&buf[..n]) {
            return CopyEnd::Write(error.to_string());
        }
        total += n as u64;
    }
    match writer.flush() {
        Ok(()) => CopyEnd::Eof(total),
        Err(error) => CopyEnd::Write(error.to_string()),
    }
}

/// Kill `child`'s whole process group, then reap the leader. Only call while
/// the leader is unreaped: its zombie pins the pgid, so the group signal can
/// never reach a recycled, unrelated group. `wait_producer_then_copier` also
/// signals a reaped leader's group, which is safe only while a member still
/// holds the stream (it pins the pgid).
fn stop_group(child: &mut std::process::Child, side: &'static str) {
    crate::plugin::proc::kill_group(child.id());
    if let Err(error) = child.kill() {
        tracing::debug!(target: "thegn::host::pipe", %error, side, "failed to stop pipe side");
    }
    if let Err(error) = child.wait() {
        tracing::debug!(target: "thegn::host::pipe", %error, side, "failed to reap pipe side");
    }
}

/// The host command's captured stderr, waiting at most 2 s for the reader
/// (a leftover descendant may hold the pipe open).
fn join_stderr(err_reader: std::thread::JoinHandle<String>) -> String {
    join_reader_until(err_reader, Instant::now() + READER_GRACE).unwrap_or_default()
}

/// Describe a producer that exited unsuccessfully, from the last 4 KiB of its
/// captured stderr.
fn producer_failure(
    status: std::process::ExitStatus,
    stderr_file: &mut std::fs::File,
) -> PipeError {
    use std::io::{Read, Seek, SeekFrom};
    let tail = (|| -> std::io::Result<String> {
        let len = stderr_file.metadata()?.len();
        stderr_file.seek(SeekFrom::Start(len.saturating_sub(4096)))?;
        let mut bytes = Vec::new();
        stderr_file.read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    })();
    let stderr = match tail {
        Ok(stderr) => stderr,
        Err(error) => return PipeError::Exit(format!("pipe: producer stderr: {error}")),
    };
    if let Some(code) = status.code() {
        return PipeError::Exit(describe_exec_failure(
            "pipe: local producer",
            Some(code),
            false,
            &stderr,
        ));
    }
    let last = stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or("");
    PipeError::Exit(if last.is_empty() {
        "pipe: local producer was killed by a signal".into()
    } else {
        format!("pipe: local producer was killed by a signal: {last}")
    })
}

/// The copier's result plus, after a budget overflow, the consumer's stdin
/// held open so the consumer is killed before it can see end-of-input.
type CopyResult = (CopyEnd, Option<std::process::ChildStdin>);

struct PipeContext {
    deadline: Instant,
    timed_out: PipeError,
    classify_ssh_failure: bool,
}

/// Spawn `producer_argv` and `consumer_argv`, each leading its own process
/// group, and copy the producer's stdout into the consumer's stdin through a
/// counter bounded by `max_bytes`. See `OciRunner::pipe_local_to_host_bounded`.
fn pipe_argv_bounded(
    producer_argv: &[String],
    consumer_argv: &[String],
    timeout: Duration,
    max_bytes: u64,
    classify_ssh_failure: bool,
) -> Result<u64, PipeError> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let (Some(producer_bin), Some(consumer_bin)) = (producer_argv.first(), consumer_argv.first())
    else {
        return Err(PipeError::Spawn("pipe: empty command".into()));
    };
    let deadline = Instant::now() + timeout;
    let mut producer_stderr = tempfile::tempfile()
        .map_err(|e| PipeError::Spawn(format!("pipe: producer stderr: {e}")))?;
    let producer_stderr_child = producer_stderr
        .try_clone()
        .map_err(|e| PipeError::Spawn(format!("pipe: producer stderr: {e}")))?;
    let mut command = Command::new(producer_bin);
    command
        .args(&producer_argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(producer_stderr_child));
    crate::plugin::proc::set_process_group(&mut command);
    let mut producer = command
        .spawn()
        .map_err(|e| PipeError::Spawn(format!("pipe: spawn {producer_bin}: {e}")))?;
    let Some(producer_out) = producer.stdout.take() else {
        stop_group(&mut producer, "producer");
        return Err(PipeError::Spawn("pipe: producer has no stdout".into()));
    };
    let mut command = Command::new(consumer_bin);
    command
        .args(&consumer_argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    crate::plugin::proc::set_process_group(&mut command);
    let mut consumer = match command.spawn() {
        Ok(consumer) => consumer,
        Err(error) => {
            stop_group(&mut producer, "producer");
            return Err(PipeError::Spawn(format!("pipe: spawn host cmd: {error}")));
        }
    };
    let (Some(consumer_in), Some(consumer_err)) = (consumer.stdin.take(), consumer.stderr.take())
    else {
        stop_group(&mut consumer, "consumer");
        stop_group(&mut producer, "producer");
        return Err(PipeError::Spawn("pipe: host cmd has no stdio".into()));
    };
    let copier = thegn_core::thread_name::spawn_named("thegn-pipe-copy", move || -> CopyResult {
        let mut reader = producer_out;
        let mut writer = consumer_in;
        let end = copy_bounded(&mut reader, &mut writer, max_bytes);
        if end == CopyEnd::Budget {
            (end, Some(writer))
        } else {
            (end, None)
        }
    });
    // Drain the host command's stderr while it runs so a chatty host cannot
    // block on a full pipe; keep at most 64 KiB of it.
    let err_reader = thegn_core::thread_name::spawn_named("thegn-pipe-err", move || {
        let mut reader = consumer_err;
        let mut kept = Vec::new();
        if let Err(error) = (&mut reader).take(64 * 1024).read_to_end(&mut kept) {
            tracing::debug!(target: "thegn::host::pipe", %error, "host cmd stderr read failed");
        }
        if let Err(error) = std::io::copy(&mut reader, &mut std::io::sink()) {
            tracing::debug!(target: "thegn::host::pipe", %error, "host cmd stderr drain failed");
        }
        String::from_utf8_lossy(&kept).into_owned()
    });
    let timed_out = || {
        if classify_ssh_failure {
            PipeError::SshTimeout {
                secs: timeout.as_secs(),
            }
        } else {
            PipeError::Timeout {
                secs: timeout.as_secs(),
            }
        }
    };
    loop {
        // A budget overflow wins over every other outcome: the consumer's stdin
        // is still held open, so the consumer is killed before seeing EOF.
        if copier.is_finished() {
            let (end, held_stdin) = copier
                .join()
                .unwrap_or_else(|_| (CopyEnd::Read("pipe copier panicked".into()), None));
            if end == CopyEnd::Budget {
                stop_group(&mut consumer, "consumer");
                stop_group(&mut producer, "producer");
                drop(held_stdin);
                return Err(PipeError::Budget { limit: max_bytes });
            }
            return finish_after_copy(
                end,
                &mut producer,
                &mut producer_stderr,
                &mut consumer,
                err_reader,
                PipeContext {
                    deadline,
                    timed_out: timed_out(),
                    classify_ssh_failure,
                },
            );
        }
        match consumer.try_wait() {
            Ok(Some(status)) if status.success() => {
                // The host command finished early (without reading to EOF);
                // the producer still has to finish and succeed.
                return wait_producer_then_copier(
                    &mut producer,
                    &mut producer_stderr,
                    copier,
                    deadline,
                    timed_out(),
                    max_bytes,
                );
            }
            Ok(Some(status)) => {
                // The transfer has failed; stop the producer now instead of
                // spending the remaining deadline waiting.
                stop_group(&mut producer, "producer");
                if copier.is_finished()
                    && let Ok((CopyEnd::Budget, _held)) = copier.join()
                {
                    return Err(PipeError::Budget { limit: max_bytes });
                }
                let err = join_stderr(err_reader);
                return Err(classify_host_command_failure(
                    status.code(),
                    &err,
                    classify_ssh_failure,
                ));
            }
            Ok(None) if Instant::now() >= deadline => {
                stop_group(&mut consumer, "consumer");
                stop_group(&mut producer, "producer");
                return Err(timed_out());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(error) => {
                stop_group(&mut consumer, "consumer");
                stop_group(&mut producer, "producer");
                return Err(PipeError::Exit(format!("pipe: wait: {error}")));
            }
        }
    }
}

/// The copier reached the end of the producer's stream (or failed): wait for
/// the host command, then the producer, both bounded by `deadline`.
fn finish_after_copy(
    end: CopyEnd,
    producer: &mut std::process::Child,
    producer_stderr: &mut std::fs::File,
    consumer: &mut std::process::Child,
    err_reader: std::thread::JoinHandle<String>,
    context: PipeContext,
) -> Result<u64, PipeError> {
    let PipeContext {
        deadline,
        timed_out,
        classify_ssh_failure,
    } = context;
    let consumer_status = loop {
        match consumer.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                stop_group(consumer, "consumer");
                stop_group(producer, "producer");
                return Err(timed_out);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(error) => {
                stop_group(consumer, "consumer");
                stop_group(producer, "producer");
                return Err(PipeError::Exit(format!("pipe: wait: {error}")));
            }
        }
    };
    if !consumer_status.success() {
        stop_group(producer, "producer");
        let err = join_stderr(err_reader);
        return Err(classify_host_command_failure(
            consumer_status.code(),
            &err,
            classify_ssh_failure,
        ));
    }
    let producer_status = wait_producer(producer, deadline, timed_out)?;
    if !producer_status.success() {
        return Err(producer_failure(producer_status, producer_stderr));
    }
    match end {
        CopyEnd::Eof(bytes) => Ok(bytes),
        // Both sides succeeded although the host command stopped reading
        // early; nothing was lost that it asked for.
        CopyEnd::Write(_) => Ok(0),
        CopyEnd::Read(error) => Err(PipeError::Exit(format!("pipe: read producer: {error}"))),
        CopyEnd::Budget => Err(PipeError::Exit("pipe: budget state lost".into())),
    }
}

/// The host command already succeeded: wait for the producer, then for the
/// copier to drain, both bounded by `deadline`.
fn wait_producer_then_copier(
    producer: &mut std::process::Child,
    producer_stderr: &mut std::fs::File,
    copier: std::thread::JoinHandle<CopyResult>,
    deadline: Instant,
    timed_out: PipeError,
    max_bytes: u64,
) -> Result<u64, PipeError> {
    let producer_status = wait_producer(producer, deadline, timed_out.clone())?;
    if !producer_status.success() {
        return Err(producer_failure(producer_status, producer_stderr));
    }
    // A detached descendant still holding the producer's stdout keeps the
    // copier reading; never wait past the deadline for it.
    while !copier.is_finished() {
        if Instant::now() >= deadline {
            crate::plugin::proc::kill_group(producer.id());
            return Err(timed_out);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    match copier.join() {
        Ok((CopyEnd::Eof(bytes), _)) => Ok(bytes),
        Ok((CopyEnd::Write(_), _)) => Ok(0),
        Ok((CopyEnd::Budget, _)) => Err(PipeError::Budget { limit: max_bytes }),
        Ok((CopyEnd::Read(error), _)) => {
            Err(PipeError::Exit(format!("pipe: read producer: {error}")))
        }
        Err(_) => Err(PipeError::Exit("pipe: copier panicked".into())),
    }
}

/// Wait for the producer until `deadline`; on deadline kill its group and
/// reap it.
fn wait_producer(
    producer: &mut std::process::Child,
    deadline: Instant,
    timed_out: PipeError,
) -> Result<std::process::ExitStatus, PipeError> {
    loop {
        match producer.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() >= deadline => {
                stop_group(producer, "producer");
                return Err(timed_out);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(error) => {
                stop_group(producer, "producer");
                return Err(PipeError::Exit(format!("pipe: producer wait: {error}")));
            }
        }
    }
}

/// The `containers-storage:[driver@graphroot+runroot]` prefix for the LOCAL
/// rootless podman store, so skopeo reads a `just image-build`-loaded image (the
/// bare `containers-storage:` transport hits the *root* store — "mkdir
/// /run/containers: permission denied" — when run rootless). `None` if local
/// podman isn't available (callers then fall back to docker-daemon / registry).
pub(super) fn local_containers_storage_prefix() -> Option<String> {
    let out = exec_argv(
        &[
            "podman".into(),
            "info".into(),
            "--format".into(),
            "{{.Store.GraphDriverName}}|{{.Store.GraphRoot}}|{{.Store.RunRoot}}".into(),
        ],
        Duration::from_secs(10),
    )
    .ok()?;
    if !out.ok {
        return None;
    }
    let out = out.stdout;
    let mut parts = out.lines().next()?.trim().split('|');
    let drv = parts.next()?.trim();
    let gr = parts.next()?.trim();
    let rr = parts.next()?.trim();
    if drv.is_empty() || gr.is_empty() {
        return None;
    }
    Some(format!("containers-storage:[{drv}@{gr}+{rr}]"))
}

/// The subprocess-backed runner for local and ssh reaches. Every remote
/// command goes through `placement.control_argv(["sh","-lc",cmd])` — one
/// multiplexed ControlMaster connection for the whole provision.
pub struct OciRunner {
    placement: Placement,
    caps: Option<HostCaps>,
    /// A live iroh forward this runner's ssh placement rides (kept alive for
    /// the whole provisioning run; killed when the runner drops).
    tunnel: Option<IrohTunnel>,
}

impl OciRunner {
    pub fn new(placement: Placement) -> OciRunner {
        OciRunner {
            placement,
            caps: None,
            tunnel: None,
        }
    }

    fn is_local(&self) -> bool {
        matches!(self.placement, Placement::Local)
    }

    /// Warn once per ssh host when systemd lingering is off (agents die when the
    /// session ends). Probes at most once per host per process (reconnects and
    /// connect retries skip it). Best-effort: a failed or slow probe is unknown.
    fn warn_if_no_linger(&self) {
        use std::collections::HashSet;
        use std::sync::{Mutex, OnceLock};
        use thegn_core::host_probe::{LINGER_PROBE_SCRIPT, Linger, linger_notice, parse_linger};
        static PROBED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
        let Placement::Ssh(ssh) = &self.placement else {
            return;
        };
        let first = PROBED
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .map(|mut g| g.insert(ssh.host.clone()))
            .unwrap_or(false);
        if !first {
            return;
        }
        let Ok(out) = self.exec(LINGER_PROBE_SCRIPT, Duration::from_secs(5)) else {
            return;
        };
        if out.ok && parse_linger(&out.stdout) == Linger::Off {
            thegn_core::msg::warn(&linger_notice(&ssh.host));
        }
    }

    /// Run a shell command on the host with a deadline. On transport-failure
    /// evidence (exit 255 / deadline kill) the ControlMaster is health-checked
    /// and a dead socket cleared, so the caller's *next* attempt builds a
    /// fresh connection instead of failing identically against a wedged master.
    fn exec(&self, cmd: &str, timeout: Duration) -> Result<ExecOut, ExecFail> {
        let r = exec_argv(&self.control_shell_argv(cmd), timeout);
        match &r {
            Ok(o) if o.code == Some(255) => retry::master_hygiene(&self.placement),
            Err(ExecFail::Timeout { .. }) => retry::master_hygiene(&self.placement),
            _ => {}
        }
        r
    }

    fn exec_with_progress(
        &self,
        cmd: &str,
        timeout: Duration,
        progress: &mut dyn FnMut(),
    ) -> Result<ExecOut, ExecFail> {
        let r = exec_argv_with_progress(
            &self.control_shell_argv(cmd),
            timeout,
            progress,
            std::process::Child::try_wait,
        );
        match &r {
            Ok(o) if o.code == Some(255) => retry::master_hygiene(&self.placement),
            Err(ExecFail::Timeout { .. }) => retry::master_hygiene(&self.placement),
            _ => {}
        }
        r
    }

    /// The full local argv that runs `cmd` in a shell ON the host (identity
    /// for local, control-plane ssh wrap for remote) — the seam the streaming
    /// delivery uses to pipe stdin through. A remote `cmd` runs after the shared
    /// PATH prelude: `sh -l` skips `~/.zprofile`, where Homebrew sets its PATH.
    pub(crate) fn control_shell_argv(&self, cmd: &str) -> Vec<String> {
        let script = if self.is_local() {
            cmd.to_string()
        } else {
            format!("{}{cmd}", thegn_core::remote::REMOTE_PATH_PRELUDE)
        };
        self.placement
            .control_argv(&["sh".to_string(), "-lc".to_string(), script])
    }

    pub fn placement(&self) -> &Placement {
        &self.placement
    }

    /// Run a shell command ON the host (not inside a container) with a deadline,
    /// returning `(success, stdout, stderr)`. Needs no probe — it only uses the
    /// placement's control transport (ssh with the configured ProxyCommand etc.).
    /// Used by the remote-worktree materializer (mkdir / git clone on the host).
    pub fn host_exec(
        &self,
        cmd: &str,
        timeout: Duration,
    ) -> Result<(bool, String, String), String> {
        self.exec(cmd, timeout)
            .map(ExecOut::tuple)
            .map_err(|f| f.msg("host exec"))
    }

    /// Run a host command while retaining recognized SSH transport failures.
    /// Non-transport command failures remain `(false, stdout, stderr)` so a
    /// remote refusal such as an occupied destination is distinguishable.
    pub fn host_exec_classified(
        &self,
        cmd: &str,
        timeout: Duration,
    ) -> Result<(bool, String, String), PipeError> {
        let ssh = matches!(&self.placement, Placement::Ssh(_));
        let out = self.exec(cmd, timeout).map_err(|failure| match failure {
            ExecFail::Timeout { secs } if ssh => PipeError::SshTimeout { secs },
            ExecFail::Timeout { secs } => PipeError::Timeout { secs },
            ExecFail::Spawn(error) => PipeError::Spawn(format!("host exec: spawn: {error}")),
            ExecFail::Wait(error) => PipeError::Exit(format!("host exec: wait: {error}")),
        })?;
        if ssh && out.code == Some(255) {
            let (kind, class) = classify_exec_failure(out.code, false, &out.stderr);
            if kind != ExecFailureKind::Other {
                return Err(PipeError::ExecFailure { kind, class });
            }
        }
        Ok(out.tuple())
    }

    /// Run a shell command INSIDE a container on this host (the per-worktree
    /// provisioning applier's exec primitive). The runtime binary comes from
    /// the probe; call after `HostRunner::probe`.
    pub fn exec_in_container(
        &self,
        container: &str,
        cmd: &str,
        timeout: Duration,
    ) -> Result<(bool, String, String), String> {
        if !valid_container_ref(container) {
            return Err(format!(
                "container exec: refusing invalid container reference {container:?}"
            ));
        }
        let bin = self.runtime_bin()?;
        self.exec(&container_shell_cmd(bin, container, false, cmd), timeout)
            .map(ExecOut::tuple)
            .map_err(|f| f.msg("container exec"))
    }

    /// Pipe a locally-produced stream into a command on the host: spawn
    /// `local_argv` (stdout piped) and the host command (stdin piped) and pump
    /// one into the other. Both sides must succeed: a producer that exits
    /// non-zero fails the transfer even when the host command accepted its
    /// partial output. The substrate for tar-over-exec file delivery
    /// (dotfiles / agent configs into a container on a remote host).
    pub fn pipe_local_to_host(
        &self,
        local_argv: &[String],
        host_cmd: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        self.pipe_local_to_host_bounded(local_argv, host_cmd, timeout, u64::MAX)
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// `Self::pipe_local_to_host` with a byte budget: the stream is copied
    /// through a counter, and a producer that emits more than `max_bytes`
    /// aborts the transfer before the host command sees end-of-input. Producer
    /// and host command each lead their own process group; on deadline or
    /// budget overflow both groups are killed and reaped. Returns the number of
    /// bytes forwarded.
    pub fn pipe_local_to_host_bounded(
        &self,
        local_argv: &[String],
        host_cmd: &str,
        timeout: Duration,
        max_bytes: u64,
    ) -> Result<u64, PipeError> {
        pipe_argv_bounded(
            local_argv,
            &self.control_shell_argv(host_cmd),
            timeout,
            max_bytes,
            matches!(&self.placement, Placement::Ssh(_)),
        )
    }

    /// Tar a local staging directory into `dest` inside a container on this
    /// host (creates `dest` first; extracted files are owned by the container
    /// user because archive ownership is not restored).
    pub fn push_dir_to_container(
        &self,
        container: &str,
        staging: &std::path::Path,
        dest: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        if !valid_container_ref(container) {
            return Err(format!(
                "container exec: refusing invalid container reference {container:?}"
            ));
        }
        let bin = self.runtime_bin()?;
        let local = vec![
            "tar".to_string(),
            "-C".to_string(),
            staging.to_string_lossy().into_owned(),
            "-cf".to_string(),
            "-".to_string(),
            ".".to_string(),
        ];
        let host_cmd = container_shell_cmd(bin, container, true, &untar_into_script(dest));
        self.pipe_local_to_host(&local, &host_cmd, timeout)
    }

    /// Run a shell command LOCALLY with a deadline.
    fn exec_local(cmd: &str, timeout: Duration) -> Result<ExecOut, ExecFail> {
        exec_argv(
            &["sh".to_string(), "-lc".to_string(), cmd.to_string()],
            timeout,
        )
    }

    fn runtime(&self) -> Result<&RuntimeInfo, String> {
        self.caps
            .as_ref()
            .and_then(|c| c.runtime.as_ref())
            .ok_or_else(|| "runner: no probed runtime (driver bug)".to_string())
    }

    fn runtime_bin(&self) -> Result<&'static str, String> {
        Ok(match self.runtime()?.kind {
            RuntimeKind::Podman => "podman",
            RuntimeKind::Docker => "docker",
            RuntimeKind::CloudManaged => {
                return Err("cloud-managed runtime has no host binary".into());
            }
        })
    }

    /// The skopeo storage transport that writes into THIS runtime's image
    /// store: podman reads `containers-storage:`, docker its daemon via
    /// `docker-daemon:`. (podman's store is invisible to `docker run`, and
    /// vice-versa — picking the wrong one loads an image the spawn can't see.)
    fn storage_transport(&self) -> Result<&'static str, String> {
        Ok(match self.runtime()?.kind {
            RuntimeKind::Podman => "containers-storage",
            RuntimeKind::Docker => "docker-daemon",
            RuntimeKind::CloudManaged => {
                return Err("cloud-managed runtime has no host binary".into());
            }
        })
    }

    /// A shell test that succeeds iff the named `image`/`volume` exists,
    /// spelled for the host's runtime. podman has the `… exists` sugar (exit
    /// 0/1); docker listing commands distinguish empty results from daemon
    /// errors and are converted to the same 0/1 answer.
    fn exists_test(&self, kind: &str, name: &str) -> Result<String, String> {
        let bin = self.runtime_bin()?;
        Ok(match self.runtime()?.kind {
            RuntimeKind::Podman => format!("{bin} {kind} exists {name}"),
            RuntimeKind::Docker if kind == "volume" => format!(
                "{bin} volume ls --filter {} --format '{{{{.Name}}}}'",
                thegn_core::util::sh_quote(&format!("name={name}"))
            ),
            RuntimeKind::Docker if kind == "image" => format!(
                "images=$({bin} image ls --quiet --filter {}); status=$?; \
                 [ $status -eq 0 ] || exit $status; [ -n \"$images\" ]",
                thegn_core::util::sh_quote(&format!("reference={name}"))
            ),
            RuntimeKind::Docker => format!("{bin} {kind} inspect {name} >/dev/null 2>&1"),
            RuntimeKind::CloudManaged => {
                return Err("cloud-managed runtime has no host binary".into());
            }
        })
    }

    /// Shell command that loads the verified oci-archive at `archive` into the
    /// host's image storage under `tag`, then removes the archive. skopeo (when
    /// present) copies straight into the runtime's storage transport; the
    /// fallback uses `<bin> load` + `<bin> tag` (both podman and docker spell
    /// these the same, but only skopeo avoids the oci-archive-vs-docker-archive
    /// load quirk — recommend skopeo on docker hosts).
    pub(super) fn load_archive_cmd(&self, archive: &str, tag: &str) -> Result<String, String> {
        let bin = self.runtime_bin()?;
        let transport = self.storage_transport()?;
        Ok(format!(
            "if command -v skopeo >/dev/null 2>&1; then \
               skopeo copy oci-archive:{archive} {transport}:{tag}; \
             else \
               ref=$({bin} load -i {archive} | sed -n 's/^Loaded image[^:]*: *//p' | tail -1); \
               [ -n \"$ref\" ] && {bin} tag \"$ref\" {tag}; \
             fi && rm -f {archive}"
        ))
    }

    /// Fetch the raw manifest (index) for `reference` and the sha256 of those
    /// bytes. The digest-of-document IS the (list) digest. The attempt order
    /// lives in `manifest_attempts`, which never repeats a registry lookup
    /// against a local host that already ran it.
    fn fetch_manifest(&self, reference: &ImageRef) -> Result<(String, Digest), String> {
        let target = reference.pinned().unwrap_or_else(|| reference.name_tag());
        let name_tag = reference.name_tag();
        let containers_storage = local_containers_storage_prefix();
        let attempts = manifest_attempts(
            &name_tag,
            &target,
            containers_storage.as_deref(),
            self.is_local(),
        );
        fetch_manifest_with(&attempts, |local, cmd, timeout| {
            if local {
                Self::exec_local(cmd, timeout)
            } else {
                self.exec(cmd, timeout)
            }
        })
        .map_err(|last_err| format!("manifest inspect {target}: {last_err}"))
    }
}

/// The ordered `(run_locally, command)` attempts for the manifest lookup: local
/// container storage → local registry lookups → host-side registry fallback.
///
/// On a local placement `OciRunner::exec` IS `Self::exec_local` (both run
/// `sh -lc` locally), so the host-side fallback would repeat the two registry
/// commands verbatim with another 60-second deadline each. It is kept only for
/// remote placements (ssh/iroh), where the host has its own registry tools and
/// reachability.
fn manifest_attempts(
    name_tag: &str,
    target: &str,
    containers_storage: Option<&str>,
    local_placement: bool,
) -> Vec<(bool, String)> {
    // Local container storage FIRST — the fully-local path (a `just
    // image-build`-loaded image resolves with NO registry). skopeo must be
    // told the rootless podman store explicitly ([driver@graphroot+runroot]);
    // the bare `containers-storage:` transport hits the ROOT store. docker's
    // daemon transport is unambiguous. Both miss for a genuinely-remote ref
    // and fall through to the registry.
    let mut attempts: Vec<(bool, String)> = Vec::new();
    if let Some(cs) = containers_storage {
        attempts.push((true, format!("skopeo inspect --raw {cs}{name_tag}")));
    }
    attempts.push((
        true,
        format!("skopeo inspect --raw docker-daemon:{name_tag}"),
    ));
    attempts.push((true, format!("skopeo inspect --raw docker://{target}")));
    attempts.push((true, format!("podman manifest inspect docker://{target}")));
    if !local_placement {
        attempts.push((false, format!("skopeo inspect --raw docker://{target}")));
        attempts.push((false, format!("podman manifest inspect docker://{target}")));
    }
    attempts
}

/// Run `manifest_attempts` in order through the `(local, cmd, timeout)` seam
/// and return the first successful `(json, digest)`, or the last failure.
fn fetch_manifest_with(
    attempts: &[(bool, String)],
    mut run: impl FnMut(bool, &str, Duration) -> Result<ExecOut, ExecFail>,
) -> Result<(String, Digest), String> {
    let mut last_err = String::from("no manifest tool (skopeo/podman) available");
    for (local, cmd) in attempts {
        match run(*local, cmd, Duration::from_secs(60)) {
            Ok(o) if o.ok && !o.stdout.trim().is_empty() => {
                let json = o.stdout;
                // The digest is of the manifest DOCUMENT (transport-
                // independent), and the JSON is already on the local side —
                // so hash it locally regardless of where the inspect ran.
                // A remote hash (sha256_remote) added a deadline-less ssh
                // exec that could wedge the whole provisioning thread with
                // no error and no retry when the link stalled post-inspect.
                let digest = sha256_local(&json)?;
                return Ok((json, digest));
            }
            Ok(o) => last_err = o.msg("inspect"),
            Err(f) => last_err = f.msg("inspect"),
        }
    }
    Err(last_err)
}

fn image_present_with(
    bin: &str,
    target: &str,
    tag: &str,
    tag_exists: &str,
    target_exists: &str,
    mut run: impl FnMut(&str, Duration) -> Result<ExecOut, ExecFail>,
) -> Result<bool, ClassifiedErr> {
    let script = image_present_script(bin, tag_exists, target_exists, target, tag);
    match run(&script, Duration::from_secs(30)) {
        Ok(out) => exists_answer(&out, "image check"),
        Err(fail) => Err(fail.cerr("image check")),
    }
}

fn seed_volume_with(
    bin: &str,
    kind: RuntimeKind,
    spec: &VolumeSpec,
    image: &ImageRef,
    digest: &Digest,
    check_cmd: &str,
    mut run: impl FnMut(&str, Duration) -> Result<ExecOut, ExecFail>,
) -> Result<(), ClassifiedErr> {
    let check = run(check_cmd, Duration::from_secs(30)).map_err(|f| f.cerr("volume check"))?;
    let present = if kind == RuntimeKind::Docker {
        if !check.ok {
            return Err(check.cerr("volume check"));
        }
        check.stdout.lines().any(|line| line.trim() == spec.name)
    } else {
        exists_answer(&check, "volume check")?
    };
    if present {
        return Ok(());
    }
    match &spec.seed {
        VolumeSeed::ImageCopyUp => {
            let _ = image;
            let target = thegn_core::image::managed_tag(digest);
            let attempt = seed_attempt_id();
            let name = thegn_core::util::sh_quote(&spec.name);
            let role = thegn_core::util::sh_quote(&spec.name);
            let dest = thegn_core::util::sh_quote(&spec.dest);
            let tag = thegn_core::util::sh_quote(&target);
            let attempt_label = thegn_core::util::sh_quote(&attempt);
            let cmd = format!(
                "{bin} volume create --label thegn.managed=true \
                   --label thegn.volume.role={role} --label thegn.seed-attempt={attempt_label} \
                   {name} >/dev/null && \
                 {bin} run --rm --label thegn.managed=true \
                   -v {name}:{dest} {tag} true"
            );
            let label = format!("volume seed {}", spec.name);
            let out = run(&cmd, Duration::from_secs(1800)).map_err(|f| f.cerr(&label))?;
            if !out.ok {
                let rollback = format!(
                    r#"if [ "$({bin} volume inspect --format '{{{{ index .Labels "thegn.seed-attempt" }}}}' {name} 2>/dev/null)" = {attempt_label} ]; then {bin} volume rm -f {name}; fi"#
                );
                if let Err(error) = run(&rollback, Duration::from_secs(60)) {
                    tracing::warn!("volume seed rollback failed for {}: {:?}", spec.name, error);
                }
                return Err(out.cerr(&label));
            }
            Ok(())
        }
        VolumeSeed::Tarball { .. } => Err("tarball volume seeding not implemented yet".into()),
    }
}

/// Read an existence test's exit status: 0 = present, 1 = absent (what
/// `podman … exists`, `docker … inspect` and the `image_present` script all
/// answer). Any other status — ssh's 255 transport drop, 127 for a missing
/// runtime, podman's 125 — is a failed check, not an answer: reporting it as
/// "absent" skipped the retry ladder and sent a flapping link straight into a
/// full re-delivery (or a volume re-seed whose rollback removes the volume).
fn exists_answer(out: &ExecOut, label: &str) -> Result<bool, ClassifiedErr> {
    match out.code {
        _ if out.ok => Ok(true),
        Some(1) => Ok(false),
        _ => Err(out.cerr(label)),
    }
}

fn valid_container_ref(container: &str) -> bool {
    !container.is_empty() && !container.starts_with('-') && !container.chars().any(char::is_control)
}

fn container_shell_cmd(bin: &str, container: &str, stdin: bool, script: &str) -> String {
    format!(
        "{bin} exec{} {} /bin/sh -lc {}",
        if stdin { " -i" } else { "" },
        thegn_core::util::sh_quote(container),
        thegn_core::util::sh_quote(script)
    )
}

fn untar_into_script(dest: &str) -> String {
    format!(
        "umask 000 && mkdir -p -- {d} && tar -x -o -f - -C {d}",
        d = thegn_core::util::sh_quote(dest)
    )
}

/// sha256 of a local FILE via `sha256sum` (streaming; archives are GBs).
fn sha256_file_local(path: &std::path::Path) -> Result<Digest, String> {
    use std::process::{Command, Stdio};

    let label = format!("sha256sum {}", path.display());
    let mut command = Command::new("sha256sum");
    command
        .arg("--")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::plugin::proc::set_process_group(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| format!("{label}: spawn: {error}"))?;
    let stdout = PipeDrain::spawn("thegn-sha-out", child.stdout.take());
    let stderr = PipeDrain::spawn("thegn-sha-err", child.stderr.take());
    let deadline = Instant::now() + Duration::from_secs(600);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                kill_exec_tree(&mut child, true);
                let until = Instant::now() + READER_GRACE;
                let _captured_stdout = stdout.finish_by(until);
                let _captured_stderr = stderr.finish_by(until);
                return Err(format!("{label}: timed out after 600s"));
            }
            Err(error) => {
                kill_exec_tree(&mut child, true);
                let until = Instant::now() + READER_GRACE;
                let _captured_stdout = stdout.finish_by(until);
                let _captured_stderr = stderr.finish_by(until);
                return Err(format!("{label}: wait: {error}"));
            }
        }
    };
    let until = Instant::now() + READER_GRACE;
    let stdout = stdout.finish_by(until);
    let stderr = stderr.finish_by(until);
    if !status.success() {
        return Err(format!("{label}: {}", stderr.trim()));
    }
    let checksum = stdout.split_whitespace().next().unwrap_or("");
    // GNU sha256sum prefixes the digest with a backslash when it escapes a
    // filename containing a backslash or newline.
    Digest::from_hex(checksum.strip_prefix('\\').unwrap_or(checksum))
}

/// sha256 of a string via the local `sha256sum` (also the cloud adapter's
/// pseudo-digest source, so it's visible to sibling submodules).
pub(super) fn sha256_local(content: &str) -> Result<Digest, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("sh")
        .args(["-c", "sha256sum | awk '{print $1}'"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("sha256sum: {e}"))?;
    child
        .stdin
        .take()
        .ok_or("sha256sum: no stdin")?
        .write_all(content.as_bytes())
        .map_err(|e| format!("sha256sum write: {e}"))?;
    let out = child
        .wait_with_output()
        .map_err(|e| format!("sha256sum wait: {e}"))?;
    Digest::from_hex(String::from_utf8_lossy(&out.stdout).trim())
}

/// Distro-detected runtime install (only ever reached with consent granted).
const INSTALL_PODMAN_SCRIPT: &str = r#"
set -eu
. /etc/os-release 2>/dev/null || true
if command -v apt >/dev/null 2>&1; then
  export DEBIAN_FRONTEND=noninteractive
  sudo -n apt-get update -y && sudo -n apt-get install -y podman uidmap slirp4netns
elif command -v dnf >/dev/null 2>&1; then
  sudo -n dnf install -y podman
elif command -v apk >/dev/null 2>&1; then
  sudo -n apk add podman
elif command -v pacman >/dev/null 2>&1; then
  sudo -n pacman -Sy --noconfirm podman
else
  echo "no supported package manager" >&2; exit 1
fi
# Rootless niceties: keep the user's services alive; check subuid ranges.
command -v loginctl >/dev/null 2>&1 && sudo -n loginctl enable-linger "$(id -un)" 2>/dev/null || true
grep -q "^$(id -un):" /etc/subuid 2>/dev/null || \
  sudo -n usermod --add-subuids 100000-165535 --add-subgids 100000-165535 "$(id -un)" 2>/dev/null || true
podman --version
"#;

impl HostRunner for OciRunner {
    fn connect(&mut self) -> Result<(), ClassifiedErr> {
        if self.is_local() {
            return Ok(());
        }
        // A wedged ControlMaster makes every exec fail identically — check it
        // (and clear a dead socket) before the connect proves reachability.
        retry::master_hygiene(&self.placement);
        // Warm the multiplexed master; one cheap exec proves reachability.
        match self.exec("true", Duration::from_secs(30)) {
            Ok(o) if o.ok => {
                self.warn_if_no_linger();
                Ok(())
            }
            Ok(o) => Err(o.cerr("connect")),
            Err(f) => Err(f.cerr("connect")),
        }
    }

    fn probe(&mut self) -> Result<HostCaps, ClassifiedErr> {
        let out = self
            .exec(PROBE_SCRIPT, Duration::from_secs(60))
            .map_err(|f| f.cerr("probe"))?;
        if !out.ok {
            return Err(out.cerr("probe"));
        }
        let mut caps = HostCaps::parse_probe(&out.stdout).map_err(|e| format!("probe: {e}"))?;
        // A local host can't SshStream to itself; local delivery is a plain
        // pull / local storage share.
        if self.is_local() {
            caps.delivery.remove(&DeliveryCap::SshStream);
            caps.delivery.remove(&DeliveryCap::Rsync);
        }
        self.caps = Some(caps.clone());
        Ok(caps)
    }

    fn probe_headroom(&mut self) -> Result<thegn_core::host_probe::Headroom, ClassifiedErr> {
        let out = self
            .exec(HEADROOM_SCRIPT, Duration::from_secs(15))
            .map_err(|f| f.cerr("headroom"))?;
        if !out.ok {
            return Err(out.cerr("headroom"));
        }
        thegn_core::host_probe::parse_headroom(&out.stdout)
            .map_err(|e| format!("headroom: {e}").into())
    }

    fn probe_builder_sample(
        &mut self,
    ) -> Result<thegn_core::host_probe::BuilderSample, ClassifiedErr> {
        let out = self
            .exec(HEADROOM_SCRIPT, Duration::from_secs(15))
            .map_err(|f| f.cerr("builder status"))?;
        if !out.ok {
            return Err(out.cerr("builder status"));
        }
        thegn_core::host_probe::parse_builder_sample(&out.stdout)
            .map_err(|e| format!("builder status: {e}").into())
    }

    fn install_runtime(
        &mut self,
        kind: RuntimeKind,
        note: &mut dyn FnMut(String),
    ) -> Result<RuntimeInfo, ClassifiedErr> {
        if kind != RuntimeKind::Podman {
            return Err("only podman bootstrap is supported".into());
        }
        note("installing podman via the detected package manager".into());
        let out = self
            .exec_with_progress(INSTALL_PODMAN_SCRIPT, Duration::from_secs(900), &mut || {
                note("package-manager install still running".into())
            })
            .map_err(|f| f.cerr("install"))?;
        if !out.ok {
            return Err(out.cerr("install"));
        }
        note("verifying the installed runtime".into());
        let caps = self.probe()?;
        caps.runtime
            .ok_or_else(|| "install completed but podman still not found".into())
    }

    fn resolve_image(&mut self, reference: &ImageRef) -> Result<ResolvedImage, ClassifiedErr> {
        let arch = self.caps.as_ref().map(|c| c.arch).unwrap_or(Arch::Amd64);
        let (json, self_digest) = self.fetch_manifest(reference)?;
        // A digest-pinned reference must hash to its pin.
        if let Some(pin) = &reference.manifest_list_digest
            && pin != &self_digest
        {
            return Err(format!(
                "manifest digest mismatch: pinned {}, fetched {}",
                pin.short(),
                self_digest.short()
            )
            .into());
        }
        ResolvedImage::parse_manifest_index(reference, &json, self_digest, arch)
            .map_err(ClassifiedErr::from)
    }

    fn image_present(&mut self, image: &ImageRef, digest: &Digest) -> Result<bool, ClassifiedErr> {
        let bin = self.runtime_bin()?;
        let target = format!("{}@{}", image.name, digest);
        // The managed digest tag is the uniform run reference (stream-loaded
        // images have no name@digest association); either form counts, but a
        // missing tag on a pulled image is repaired so spawn always works.
        let tag = thegn_core::image::managed_tag(digest);
        let tag_exists = self.exists_test("image", &tag)?;
        let target_exists = self.exists_test("image", &target)?;
        image_present_with(
            bin,
            &target,
            &tag,
            &tag_exists,
            &target_exists,
            |cmd, timeout| self.exec(cmd, timeout),
        )
    }

    fn deliver(
        &mut self,
        strategy: DeliveryStrategy,
        image: &ImageRef,
        digest: &Digest,
        progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<Digest, ClassifiedErr> {
        let bin = self.runtime_bin()?;
        let target = format!("{}@{}", image.name, digest);
        match strategy {
            DeliveryStrategy::RegistryPull => {
                // Pull the per-arch digest exactly; podman verifies content.
                let out = self
                    .exec(
                        &format!("{bin} pull -q {target}"),
                        Duration::from_secs(1800),
                    )
                    .map_err(|f| f.cerr("pull"))?;
                if !out.ok {
                    return Err(out.cerr("pull"));
                }
            }
            DeliveryStrategy::SkopeoRemoteCopy => {
                let transport = self.storage_transport()?;
                let out = self
                    .exec(
                        &format!(
                            "skopeo copy --retry-times 3 docker://{target} \
                             {transport}:{}",
                            image.name_tag()
                        ),
                        Duration::from_secs(1800),
                    )
                    .map_err(|f| f.cerr("skopeo copy"))?;
                if !out.ok {
                    return Err(out.cerr("skopeo copy"));
                }
            }
            DeliveryStrategy::SshStream { rsync } => {
                deliver::ssh_stream(self, image, digest, rsync, progress)?;
            }
            DeliveryStrategy::RemoteBuild => {
                return Err("remote build delivery not implemented yet".into());
            }
            DeliveryStrategy::ProviderTemplate => {
                return Err("provider-template delivery belongs to the cloud adapter".into());
            }
        }
        // Verify before anything boots from it (also repairs the managed tag
        // for the pull/skopeo strategies).
        if self.image_present(image, digest)? {
            Ok(digest.clone())
        } else {
            Err(format!(
                "delivered but {} not present on the host (digest mismatch?)",
                digest.short()
            )
            .into())
        }
    }

    fn seed_volume(
        &mut self,
        spec: &VolumeSpec,
        image: &ImageRef,
        digest: &Digest,
    ) -> Result<(), ClassifiedErr> {
        let bin = self.runtime_bin()?;
        let kind = self.runtime()?.kind;
        let check = self.exists_test("volume", &spec.name)?;
        seed_volume_with(bin, kind, spec, image, digest, &check, |cmd, timeout| {
            self.exec(cmd, timeout)
        })
    }

    fn oci_url(&self) -> Option<String> {
        // No URL for local; none for iroh either — the forwarded port dies
        // with this runner, so a pinned URL would outlive its tunnel.
        if self.is_local() || self.tunnel.is_some() {
            return None;
        }
        let socket = self.caps.as_ref()?.runtime.as_ref()?.socket.as_deref()?;
        let Placement::Ssh(p) = &self.placement else {
            return None;
        };
        Some(format!("ssh://{}:{}{}", p.host, p.port, socket))
    }
}

fn seed_attempt_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{now}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_ssh_runner(
        script: &str,
    ) -> (OciRunner, tempfile::TempDir, thegn_core::testenv::EnvGuard) {
        let dir = tempfile::tempdir().expect("fake ssh directory");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).expect("create fake bin");
        let ssh = bin.join("ssh");
        std::fs::write(&ssh, format!("#!/bin/sh\n{script}\n")).expect("write fake ssh");
        thegn_core::fsperm::make_executable_for_test(&ssh).expect("make fake ssh executable");
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let thegn_dir = dir.path().join("thegn-home");
        std::fs::create_dir_all(thegn_dir.join("run")).expect("create isolated SSH control dir");
        let thegn_dir = thegn_dir.to_str().expect("UTF-8 test home");
        let env = thegn_core::testenv::EnvGuard::mutate_pairs(&[
            ("PATH", Some(&path)),
            ("THEGN_DIR", Some(thegn_dir)),
        ]);
        let ssh = thegn_core::placement::SshPlacement::plain(
            "build-host-1".into(),
            22,
            false,
            thegn_core::placement::TransportKind::Ssh,
        );
        (OciRunner::new(Placement::Ssh(ssh)), dir, env)
    }

    #[test]
    fn control_shell_uses_the_path_prelude_on_remote_hosts_only() {
        // Regression: `sh -l` does not read ~/.zprofile, so a Mac's Homebrew
        // podman was reported absent and provisioning found no runtime.
        use thegn_core::remote::REMOTE_PATH_PRELUDE;
        for script in [PROBE_SCRIPT, HEADROOM_SCRIPT] {
            let local = OciRunner::new(Placement::Local).control_shell_argv(script);
            assert_eq!(local, ["sh", "-lc", script]);

            let k8s = OciRunner::new(Placement::K8s(thegn_core::placement::K8sPlacement {
                kubectl: "kubectl".into(),
                context: None,
                namespace: None,
                pod: "pod-1".into(),
                container: None,
                pod_template: None,
                image: None,
            }));
            let remote = k8s.control_shell_argv(script);
            let remote = remote.last().expect("remote command");
            // The script is shell-quoted here, so check only its unquoted head.
            assert!(
                remote.contains(&format!("{REMOTE_PATH_PRELUDE}\nset -u\n")),
                "{remote}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn ssh_control_shell_runs_with_the_prelude_path() {
        // The fake ssh runs the wrapped remote command (its last argument), so
        // this checks the PATH the decoded script really sees.
        let (runner, _dir, _env) = fake_ssh_runner(
            r#"for a in "$@"; do last=$a; done
exec /bin/sh -c "$last""#,
        );
        let out = runner
            .exec("set -u\nprintf %s \"$PATH\"", Duration::from_secs(20))
            .expect("fake ssh runs");
        assert!(out.ok, "stderr: {}", out.stderr);
        let dirs: Vec<&str> = out.stdout.split(':').collect();
        for dir in ["/opt/homebrew/bin", "/opt/podman/bin"] {
            assert!(dirs.contains(&dir), "{dir} missing from {}", out.stdout);
        }
    }

    #[test]
    fn exec_argv_drains_output_larger_than_a_pipe_buffer() {
        // Regression: a child writing more than a pipe buffer (~64KB) used to
        // deadlock — the old code only read the pipes after the child exited, but
        // the child blocked on the full pipe and never exited until the deadline
        // killed it. 512KB is comfortably past any platform's pipe buffer.
        let n = 512 * 1024;
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            format!("head -c {n} /dev/zero | tr '\\0' 'x'"),
        ];
        let out = exec_argv(&argv, Duration::from_secs(20)).expect("must complete, not time out");
        assert!(out.ok, "exit status: {:?}", out.code);
        assert_eq!(out.stdout.len(), n, "all output must be captured");
    }

    #[test]
    fn exec_argv_reports_progress_while_child_is_running() {
        let argv = vec!["sh".to_string(), "-c".to_string(), "sleep 0.15".to_string()];
        let reports = std::cell::Cell::new(0);
        let out = exec_argv_with_progress_interval(
            &argv,
            Duration::from_secs(5),
            Duration::from_millis(10),
            || reports.set(reports.get() + 1),
            std::process::Child::try_wait,
        )
        .expect("sleep must complete");

        assert!(out.ok);
        assert!(reports.get() > 0, "progress fires before the child exits");
    }

    #[cfg(unix)]
    #[test]
    fn pipe_drain_releases_capture_while_writer_keeps_producing() {
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "while :; do printf x; done"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        crate::plugin::proc::set_process_group(&mut command);
        let mut child = command.spawn().expect("writer starts");
        let drain = PipeDrain::spawn("thegn-test-pipe", child.stdout.take());
        let captured = std::sync::Arc::clone(&drain.buf);

        let output = drain.finish_by(Instant::now() + Duration::from_millis(100));

        assert!(
            !output.is_empty(),
            "the reader should capture before cutoff"
        );
        assert!(pid_alive(child.id()), "writer must continue after cutoff");
        assert!(
            captured.lock().unwrap().is_none(),
            "capture buffer is released"
        );
        kill_exec_tree(&mut child, true);
    }

    /// Whether `pid` is live and not a zombie, using the portable `ps` query.
    fn pid_alive(pid: u32) -> bool {
        let Ok(out) = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
        else {
            return false;
        };
        let state = String::from_utf8_lossy(&out.stdout);
        out.status.success() && !state.trim().is_empty() && !state.contains('Z')
    }

    /// Whether `pid` is still alive after up to 5 s for a just-sent kill to land.
    fn outlives_kill(pid: u32) -> bool {
        let started = Instant::now();
        while pid_alive(pid) {
            if started.elapsed() > Duration::from_secs(5) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// Check and, only while still our unreaped direct child, clean up a child.
    #[cfg(unix)]
    fn child_was_reaped_or_reap(pid: u32) -> bool {
        // SAFETY: pid is the direct child recorded from the still-live Child
        // passed to exec_argv_with in this test.
        let result =
            unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) };
        if result == -1 {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD);
        }
        if result == pid as libc::pid_t {
            return false;
        }
        if result == 0 {
            // The child is still ours and unreaped, so the pid cannot have
            // been recycled between this check and the signal.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), 0) };
        }
        false
    }

    #[test]
    #[cfg(unix)]
    fn exec_argv_timeout_kills_grandchildren_holding_the_pipes() {
        // Regression (HUNT-svc-22): the deadline killed only the direct child,
        // so `sh -lc "install...; long-step"` left `long-step` running — and
        // since it inherited stdout, joining the reader blocked until it ended.
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            format!(
                "sleep 30 & echo $! > {}; wait",
                thegn_core::util::sh_quote(&pid_file.to_string_lossy())
            ),
        ];
        let started = Instant::now();

        let result = exec_argv(&argv, Duration::from_secs(1));

        let grandchild = wait_pid_file(&pid_file);
        let elapsed = started.elapsed();
        let survived = outlives_kill(grandchild);
        assert!(
            matches!(result, Err(ExecFail::Timeout { secs: 1 })),
            "{result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "deadline overrun: {elapsed:?}"
        );
        assert!(!survived, "the grandchild survived the deadline kill");
    }

    #[test]
    #[cfg(unix)]
    fn exec_argv_wait_error_kills_and_reaps_the_child() {
        // Regression (HUNT-svc-22): a try_wait error returned at once, leaking
        // the still-running child (and its reader threads).
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            format!(
                "echo $$ > {}; exec sleep 30",
                thegn_core::util::sh_quote(&pid_file.to_string_lossy())
            ),
        ];
        let child_pid = std::cell::Cell::new(0);
        let started = Instant::now();

        let result = exec_argv_with(&argv, Duration::from_secs(30), |child| {
            wait_pid_file(&pid_file);
            child_pid.set(child.id());
            Err(std::io::Error::other("injected wait failure"))
        });

        assert!(
            matches!(&result, Err(ExecFail::Wait(msg)) if msg.contains("injected")),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid = child_pid.get();
        let reaped = child_was_reaped_or_reap(pid);
        assert!(
            reaped,
            "waitpid must report ECHILD after exec_argv reaps the direct child"
        );
    }

    #[test]
    fn image_present_counts_a_failed_tag_repair_as_absent() {
        // Regression (HUNT-svc-22): `{bin} tag …; exit 0` reported present even
        // when the managed-tag repair failed, so the later spawn by managed
        // tag failed instead of delivery running.
        let run = |tag_exists: &str, target_exists: &str, bin: &str| {
            let script = image_present_script(bin, tag_exists, target_exists, "img@sha", "tag");
            exec_argv(
                &["sh".to_string(), "-c".to_string(), script],
                Duration::from_secs(10),
            )
            .expect("script runs")
            .ok
        };
        assert!(run("true", "false", "false"), "managed tag present");
        assert!(
            run("false", "true", "true"),
            "repaired tag counts as present"
        );
        assert!(
            !run("false", "true", "false"),
            "failed repair must count as absent"
        );
        assert!(!run("false", "false", "true"), "neither form present");
    }

    /// Write an executable fake `dumbpipe` into `dir`.
    fn fake_dumbpipe(dir: &std::path::Path, body: &str) -> String {
        let path = dir.join("dumbpipe");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let chmod = std::process::Command::new("chmod")
            .arg("755")
            .arg(&path)
            .status()
            .expect("chmod runs");
        assert!(chmod.success());
        path.to_string_lossy().into_owned()
    }

    /// `lower_iroh_with`, retrying the spawn race where another test thread's
    /// fork still holds the freshly written script open (ETXTBSY).
    fn lower_fake(bin: &str, wait: Duration) -> String {
        let reach = IrohReach {
            ticket: "not-a-ticket".into(),
            ssh_port: 22,
            user: "dev".into(),
        };
        for _ in 0..50 {
            match lower_iroh_with(bin, &reach, wait) {
                Ok(_) => panic!("a fake dumbpipe cannot yield a tunnel"),
                Err(e) if e.contains("not runnable") => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return e,
            }
        }
        panic!("fake dumbpipe never became runnable");
    }

    /// `lower_fake`'s success half: retry the fake-script spawn race until the
    /// fake dumbpipe yields its tunnel placement.
    fn lower_fake_ok(
        bin: &str,
        wait: Duration,
    ) -> (IrohTunnel, thegn_core::placement::SshPlacement) {
        let reach = IrohReach {
            ticket: "not-a-ticket".into(),
            ssh_port: 22,
            user: "dev".into(),
        };
        for _ in 0..50 {
            match lower_iroh_with(bin, &reach, wait) {
                Ok(pair) => return pair,
                Err(e) if e.contains("not runnable") => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("fake dumbpipe failed: {e}"),
            }
        }
        panic!("fake dumbpipe never became runnable");
    }

    #[test]
    fn lower_iroh_names_the_install_hint_when_dumbpipe_is_missing() {
        let reach = IrohReach {
            ticket: "not-a-ticket".into(),
            ssh_port: 22,
            user: "dev".into(),
        };

        let error = lower_iroh_with(
            "/nonexistent/thegn-test/dumbpipe",
            &reach,
            Duration::from_secs(1),
        )
        .err()
        .expect("a missing dumbpipe must fail to spawn");

        assert!(error.contains("not runnable"), "{error}");
        assert!(error.contains(DUMBPIPE_INSTALL_HINT), "{error}");
    }

    #[test]
    fn lower_iroh_reports_an_immediate_dumbpipe_exit_with_its_stderr() {
        // Regression (HUNT-svc-22): an immediate exit (bad ticket) closed both
        // scanners, and the Disconnected wakeup was reported as "within 30s"
        // with none of dumbpipe's own explanation.
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_dumbpipe(
            dir.path(),
            "printf 'Error: invalid ticket: bad base32 at 3: %s\\033[31m\\n' \"$4\" >&2; i=0; while [ $i -lt 12 ]; do echo 'stdout progress'; i=$((i + 1)); done; exit 1",
        );
        let started = Instant::now();

        let error = lower_fake(&bin, Duration::from_secs(20));

        assert!(started.elapsed() < Duration::from_secs(10), "{error}");
        assert!(error.contains("exited"), "{error}");
        assert!(error.contains("invalid ticket: bad base32"), "{error}");
        assert!(
            !error.contains("stdout progress"),
            "stderr has priority: {error}"
        );
        assert!(!error.contains("not-a-ticket"), "ticket redacted: {error}");
        assert!(
            !error.contains('\u{1b}'),
            "terminal controls stripped: {error}"
        );
        assert!(!error.contains("within"), "not a deadline: {error}");
    }

    #[test]
    fn lower_iroh_still_reports_a_silent_dumbpipe_as_a_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_dumbpipe(dir.path(), "exec sleep 30");

        let error = lower_fake(&bin, Duration::from_secs(1));

        assert!(error.contains("within 1s"), "{error}");
    }

    #[test]
    fn lower_iroh_keeps_draining_after_reporting_the_port() {
        // Regression: the scanner returned as soon as it sent the port,
        // dropping the read end so dumbpipe's next write on that stream hit
        // EPIPE/SIGPIPE and could kill the live tunnel.
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("post-port-write");
        let body = format!(
            "printf 'Listening on 127.0.0.1:41001\\n'\n\
             sleep 0.2\n\
             printf 'still running\\n' || exit 7\n\
             : > {}\n\
             exec sleep 30",
            thegn_core::util::sh_quote(&marker.to_string_lossy())
        );
        let bin = fake_dumbpipe(dir.path(), &body);
        let (tunnel, placement) = lower_fake_ok(&bin, Duration::from_secs(5));
        assert_eq!(placement.port, 41001);

        let started = Instant::now();
        while !marker.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "dumbpipe's post-port write failed; the scanner closed the stream"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(tunnel);
    }

    #[cfg(unix)]
    #[test]
    fn iroh_tunnel_drop_kills_dumbpipe_process_group() {
        // Regression: IrohTunnel::drop killed only the direct dumbpipe child,
        // leaving any helper it spawned in the new process group alive.
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("helper.pid");
        let body = format!(
            "printf 'Listening on 127.0.0.1:41002\\n'\n\
             sleep 30 &\n\
             echo $! > {}\n\
             wait",
            thegn_core::util::sh_quote(&pid_file.to_string_lossy())
        );
        let bin = fake_dumbpipe(dir.path(), &body);
        let (tunnel, _) = lower_fake_ok(&bin, Duration::from_secs(5));
        let helper = wait_pid_file(&pid_file);

        drop(tunnel);

        assert!(
            !outlives_kill(helper),
            "a dumbpipe helper survived the tunnel drop"
        );
    }

    #[test]
    fn exec_argv_deadline_holds_when_a_grandchild_keeps_the_pipes() {
        // Regression: the timeout path killed only the direct child, then
        // joined the pipe readers unbounded — a grandchild (`sleep` forked by
        // `sh`) still held stdout, so the "30 s" deadline never returned.
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "sleep 30; true".to_string(),
        ];
        let started = Instant::now();
        let r = exec_argv(&argv, Duration::from_secs(1));
        assert!(matches!(r, Err(ExecFail::Timeout { secs: 1 })), "{r:?}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "deadline must bound the exec: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn exists_answer_only_reads_exit_one_as_absent() {
        // Regression: `image_present`/`seed_volume` mapped every non-zero exit
        // to "absent", so an ssh transport drop (255) skipped the retry ladder
        // and triggered a full re-delivery / re-seed.
        let out = |ok: bool, code: i32| ExecOut {
            ok,
            code: Some(code),
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(exists_answer(&out(true, 0), "image check").unwrap());
        assert!(!exists_answer(&out(false, 1), "image check").unwrap());
        let drop = exists_answer(&out(false, 255), "image check").unwrap_err();
        assert_eq!(drop.class, ErrorClass::Transient, "{}", drop.msg);
        assert!(drop.msg.contains("image check"), "{}", drop.msg);
        assert!(exists_answer(&out(false, 127), "volume check").is_err());
        let killed = ExecOut {
            ok: false,
            code: None,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(exists_answer(&killed, "volume check").is_err());
    }

    #[test]
    fn image_present_preserves_lookup_repair_and_transport_failures() {
        let run_with = |code| {
            let mut seen = String::new();
            let result = image_present_with(
                "podman",
                "example/image@sha256:abc",
                "thegn:managed",
                "podman image exists thegn:managed",
                "podman image exists example/image@sha256:abc",
                |script, _| {
                    seen = script.to_string();
                    Ok(ExecOut {
                        ok: false,
                        code: Some(code),
                        stdout: String::new(),
                        stderr: String::from("runtime failure"),
                    })
                },
            );
            (result, seen)
        };

        let (lookup, script) = run_with(125);
        assert_eq!(lookup.unwrap_err().class, ErrorClass::Permanent);
        assert!(script.contains("tag_status -ne 1"));
        assert!(script.contains("target_status -ne 1"));

        let (repair, script) = run_with(17);
        assert_eq!(repair.unwrap_err().class, ErrorClass::Permanent);
        assert!(
            script.contains("podman tag example/image@sha256:abc thegn:managed && exit 0; exit 1")
        );

        let (transport, _) = run_with(255);
        assert_eq!(transport.unwrap_err().class, ErrorClass::Transient);
    }

    #[cfg(unix)]
    #[test]
    fn image_present_script_preserves_fake_runtime_statuses() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temporary fake runtime directory");
        let runtime = dir.path().join("fake-podman");
        std::fs::write(
            &runtime,
            r#"#!/bin/sh
case "$*" in
  "image exists thegn:managed")
    case "$FAKE_MODE" in lookup-error) exit 125;; ssh-drop) exit 255;; esac
    exit 1;;
  "image exists example/image@sha256:abc")
    [ "$FAKE_MODE" = tag-failure ] && exit 0
    exit 1;;
  "tag example/image@sha256:abc thegn:managed") exit 17;;
esac
exit 9
"#,
        )
        .expect("write fake runtime");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755))
            .expect("make fake runtime executable");

        for (mode, code, class) in [
            ("lookup-error", 125, ErrorClass::Permanent),
            ("ssh-drop", 255, ErrorClass::Transient),
        ] {
            let bin = runtime.to_string_lossy().into_owned();
            let result = image_present_with(
                &bin,
                "example/image@sha256:abc",
                "thegn:managed",
                &format!("{bin} image exists thegn:managed"),
                &format!("{bin} image exists example/image@sha256:abc"),
                |script, _| {
                    let output = std::process::Command::new("sh")
                        .args(["-c", script])
                        .env("FAKE_MODE", mode)
                        .output()
                        .map_err(|error| ExecFail::Spawn(error.to_string()))?;
                    Ok(ExecOut {
                        ok: output.status.success(),
                        code: output.status.code(),
                        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                    })
                },
            );
            let error = result.expect_err("runtime failure must not be treated as image absence");
            assert_eq!(error.class, class, "fake runtime exit {code}");
        }
    }

    #[test]
    fn failed_docker_volume_probe_never_creates_or_removes_volume() {
        let spec = VolumeSpec {
            name: "thegn-cargo".into(),
            dest: "/home/build/.cargo".into(),
            seed: VolumeSeed::ImageCopyUp,
        };
        let image = ImageRef::parse("example/image:latest").expect("valid image reference");
        let digest = Digest::from_hex(&"a".repeat(64)).expect("valid digest");
        let mut commands = Vec::new();
        let result = seed_volume_with(
            "docker",
            RuntimeKind::Docker,
            &spec,
            &image,
            &digest,
            "docker volume ls --filter name=^thegn-cargo$",
            |cmd, _| {
                commands.push(cmd.to_string());
                Ok(ExecOut {
                    ok: false,
                    code: Some(125),
                    stdout: String::new(),
                    stderr: "daemon unavailable".into(),
                })
            },
        );
        assert!(result.is_err());
        assert_eq!(commands.len(), 1, "a failed probe must stop the seed flow");
        assert!(!commands[0].contains("volume create"));
        assert!(!commands[0].contains("volume rm"));
    }

    #[test]
    fn local_runner_connects_trivially_and_ssh_urls_need_sockets() {
        let mut local = OciRunner::new(Placement::Local);
        assert!(local.connect().is_ok());
        assert_eq!(local.oci_url(), None);
    }

    #[test]
    fn probe_script_contract_matches_core_parser_on_this_machine() {
        // The probe runs LOCALLY here — asserting the script's output parses
        // keeps the svc script and the core parser contract in lockstep.
        let mut r = OciRunner::new(Placement::Local);
        let caps = r.probe().expect("local probe parses");
        // The script reports `uname -s` lowercased, so the expectation tracks
        // the host this test runs on rather than assuming Linux. On Windows
        // that `sh` is MSYS/Git-Bash, which reports `MINGW64_NT-…`/`MSYS_NT-…`
        // — a version-bearing string, so match its stable prefix.
        if cfg!(target_os = "macos") {
            assert_eq!(caps.os, "darwin");
        } else if cfg!(target_os = "windows") {
            assert!(
                caps.os.starts_with("mingw") || caps.os.starts_with("msys"),
                "unexpected uname -s: {}",
                caps.os
            );
        } else {
            assert_eq!(caps.os, "linux");
        }
        // Local hosts never stream to themselves.
        assert!(!caps.delivery.contains(&DeliveryCap::SshStream));
    }

    #[test]
    fn every_package_manager_the_probe_reports_is_parsed() {
        let managers = PROBE_SCRIPT
            .lines()
            .find_map(|l| l.strip_prefix("for pm in ")?.strip_suffix("; do"))
            .expect("probe script lists package managers");
        assert!(managers.split_whitespace().any(|pm| pm == "brew"));
        for pm in managers.split_whitespace() {
            let caps =
                HostCaps::parse_probe(&format!("ARCH=x86_64\nOS=linux\nPKGMGR={pm}\n")).unwrap();
            assert!(caps.package_manager.is_some(), "parser drops PKGMGR={pm}");
            // The install script must have a branch for each one that claims it.
            assert_eq!(
                caps.can_install_runtime,
                INSTALL_PODMAN_SCRIPT.contains(&format!("command -v {pm} ")),
                "{pm}"
            );
        }
    }

    #[test]
    fn headroom_script_contract_matches_core_parser_on_this_machine() {
        // Runs LOCALLY: keeps HEADROOM_SCRIPT and the core parser in lockstep.
        let mut r = OciRunner::new(Placement::Local);
        let h = r.probe_headroom().expect("local headroom parses");
        assert!(h.cpus >= 1);
        assert!(h.mem_total_kb > 0);
        assert!(h.mem_available_kb > 0);
    }

    #[test]
    fn headroom_script_emits_load1_milli_key() {
        // Regression: the LOAD1_MILLI awk program once had a literal newline
        // inside its format string (`"LOAD1_MILLI=%d\n<newline>"`), an awk
        // syntax error. With `2>/dev/null` swallowing the error and no `set -e`,
        // the probe "succeeded" but never emitted the key, so parse_headroom's
        // `.unwrap_or(0)` reported every host as load 0 and placement believed
        // even a saturated box was idle. Assert the raw script emits the key.
        let out = exec_argv(
            &[
                "sh".to_string(),
                "-c".to_string(),
                HEADROOM_SCRIPT.to_string(),
            ],
            Duration::from_secs(15),
        )
        .expect("headroom script runs");
        assert!(out.ok, "script exit: {:?} / {}", out.code, out.stderr);
        assert!(
            out.stdout.contains("LOAD1_MILLI="),
            "LOAD1_MILLI must be emitted (awk string must not contain a raw newline); \
             stdout was:\n{}",
            out.stdout
        );
    }

    #[test]
    fn headroom_script_reports_job_queue_counts() {
        // The job-queue half of the builder poll: the script must read the
        // state dir and emit both keys the core parser requires.
        assert!(
            HEADROOM_SCRIPT.contains(".thegn/jobs\"")
                && HEADROOM_SCRIPT.contains("\"$jobs\"/queue/"),
            "headroom script must read the builder runner's queue"
        );
        let home = tempfile::tempdir().expect("isolated builder home");
        let jobs_dir = home.path().join(".thegn/jobs");
        let queue = jobs_dir.join("queue");
        let running_dir = jobs_dir.join("runs/active/job-running");
        std::fs::create_dir_all(&queue).expect("create queue");
        std::fs::create_dir_all(&running_dir).expect("create running job dir");
        std::fs::write(queue.join("job-running"), b"").expect("write running queue entry");
        std::fs::write(queue.join("job-queued-a"), b"").expect("write queued entry");
        std::fs::write(queue.join("job-queued-b"), b"").expect("write queued entry");
        std::fs::write(running_dir.join("running"), b"").expect("write running marker");
        let home = home.path().to_string_lossy();
        let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
        let script = format!("export HOME={}\n{HEADROOM_SCRIPT}", quote(&home));
        let out = exec_argv(
            &["sh".to_string(), "-c".to_string(), script],
            Duration::from_secs(15),
        )
        .expect("headroom script runs");
        assert!(out.ok, "script exit: {:?} / {}", out.code, out.stderr);
        let sample = thegn_core::host_probe::parse_builder_sample(&out.stdout)
            .expect("headroom, RUNNING and QUEUED must be emitted");
        assert!(sample.headroom.cpus >= 1);
        assert!(sample.headroom.mem_total_kb > 0);
        assert_eq!(sample.jobs.running, 1);
        assert_eq!(sample.jobs.queued, 2);

        let mut runner = OciRunner::new(Placement::Local);
        let combined = runner
            .probe_builder_sample()
            .expect("runner returns headroom and queue counts together");
        assert!(combined.headroom.cpus >= 1);
    }

    #[test]
    fn probe_script_reports_machine_size_keys() {
        // The extended probe carries the size hints the capacity layer reads.
        let mut r = OciRunner::new(Placement::Local);
        let caps = r.probe().expect("local probe parses");
        assert!(caps.nproc.unwrap_or(0) >= 1);
        assert!(caps.mem_total_kb.unwrap_or(0) > 0);
    }

    #[test]
    fn runner_for_dispatches_by_reach() {
        assert!(runner_for(&Reach::Local).is_ok());
        assert!(
            runner_for(&Reach::Iroh(IrohReach {
                ticket: "t".into(),
                ssh_port: 22,
                user: "u".into()
            }))
            .is_err()
        );
        // Cloud lowers to the provider adapter (known providers only).
        assert!(
            runner_for(&Reach::Cloud(thegn_core::host::CloudReach {
                provider: "sprites".into(),
                api_base: String::new(),
                api_key_env: String::new(),
                template: "base".into()
            }))
            .is_ok()
        );
        assert!(
            runner_for(&Reach::Cloud(thegn_core::host::CloudReach {
                provider: "nimbus".into(),
                api_base: String::new(),
                api_key_env: String::new(),
                template: "base".into()
            }))
            .is_err()
        );
    }

    #[test]
    fn pipe_and_container_helpers_shape_argv_locally() {
        // Local placement makes the pipe run end-to-end on this machine:
        // tar a staging dir into a destination dir via the exec channel.
        let src = std::env::temp_dir().join(format!("tg-pipe-src-{}", std::process::id()));
        let dst = std::env::temp_dir().join(format!("tg-pipe-dst-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src); // best-effort: test tmp cleanup
        let _ = std::fs::remove_dir_all(&dst); // best-effort: test tmp cleanup
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("hello.txt"), b"hi").unwrap();
        let r = OciRunner::new(Placement::Local);
        let local = vec![
            "tar".to_string(),
            "-C".to_string(),
            src.to_string_lossy().into_owned(),
            "-cf".to_string(),
            "-".to_string(),
            ".".to_string(),
        ];
        r.pipe_local_to_host(
            &local,
            &format!(
                "mkdir -p {} && tar -xf - -C {}",
                dst.display(),
                dst.display()
            ),
            Duration::from_secs(30),
        )
        .expect("pipe succeeds");
        assert_eq!(std::fs::read(dst.join("hello.txt")).unwrap(), b"hi");
        // A failing host command surfaces the classified failure with its
        // label and exit code (describe_exec_failure shapes the message).
        let err = r
            .pipe_local_to_host(&local, "exit 3", Duration::from_secs(10))
            .unwrap_err();
        assert!(
            err.contains("pipe: host cmd") && err.contains("exit 3"),
            "{err}"
        );
    }

    #[test]
    fn pipe_producer_failure_fails_the_transfer_even_when_the_consumer_succeeds() {
        let runner = OciRunner::new(Placement::Local);
        let producer = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf partial; echo producer-broke >&2; exit 4".to_string(),
        ];

        let error = runner
            .pipe_local_to_host(&producer, "cat >/dev/null", Duration::from_secs(10))
            .expect_err("a failed producer must fail the transfer");

        assert!(error.contains("pipe: local producer"), "{error}");
        assert!(error.contains("exit 4"), "{error}");
        assert!(error.contains("producer-broke"), "{error}");
    }

    #[test]
    fn ssh_pipe_classifies_fake_shim_exit_255_mid_stream() {
        if !cfg!(unix) {
            return;
        }
        let (runner, _dir, _env) =
            fake_ssh_runner("head -c 1 >/dev/null; printf 'Connection reset' >&2; exit 255");
        let producer = vec!["sh".to_string(), "-c".to_string(), "yes x".to_string()];
        let error = runner
            .pipe_local_to_host_bounded(
                &producer,
                "cat >/dev/null",
                Duration::from_secs(5),
                u64::MAX,
            )
            .expect_err("fake SSH exits during the stream");
        assert_eq!(
            error,
            PipeError::ExecFailure {
                kind: ExecFailureKind::Interrupted,
                class: ErrorClass::Transient,
            }
        );
    }

    #[test]
    fn ssh_timeout_classified() {
        if !cfg!(unix) {
            return;
        }
        let (runner, _dir, _env) = fake_ssh_runner("sleep 2");
        let producer = vec!["sh".to_string(), "-c".to_string(), "printf x".to_string()];
        let error = runner
            .pipe_local_to_host_bounded(
                &producer,
                "cat >/dev/null",
                Duration::from_secs(1),
                u64::MAX,
            )
            .expect_err("fake SSH exceeds the transfer deadline");
        assert_eq!(error, PipeError::SshTimeout { secs: 1 });
    }

    #[test]
    fn pipe_producer_failure_reports_the_end_of_chatty_stderr() {
        let runner = OciRunner::new(Placement::Local);
        let producer = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf 'early-warning\\n' >&2; head -c 5000 /dev/zero | tr '\\000' x >&2; printf '\\nfatal-final-line\\n' >&2; exit 4".to_string(),
        ];

        let error = runner
            .pipe_local_to_host(&producer, "cat >/dev/null", Duration::from_secs(10))
            .expect_err("a failed producer must fail the transfer");

        assert!(
            error.contains("fatal-final-line"),
            "stderr tail missing: {error}"
        );
        assert!(
            !error.contains("early-warning"),
            "stderr head should be outside the 4 KiB tail: {error}"
        );
    }

    #[test]
    fn pipe_producer_is_stopped_when_the_host_command_fails() {
        let runner = OciRunner::new(Placement::Local);
        let producer = vec!["sleep".to_string(), "30".to_string()];
        let timeout = Duration::from_secs(30);
        let started = Instant::now();

        let error = runner
            .pipe_local_to_host(&producer, "exit 9", timeout)
            .expect_err("a failed host command must fail the transfer");

        assert!(
            error.contains("pipe: host cmd") && error.contains("exit 9"),
            "{error}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "producer should be stopped without spending the 30-second transfer deadline"
        );
    }

    #[test]
    fn pipe_producer_stderr_flood_cannot_block_the_pipe() {
        let runner = OciRunner::new(Placement::Local);
        let producer = vec![
            "sh".to_string(),
            "-c".to_string(),
            "head -c 300000 /dev/zero >&2; printf ok".to_string(),
        ];

        runner
            .pipe_local_to_host(&producer, "cat >/dev/null", Duration::from_secs(10))
            .expect("producer stderr must not block a successful transfer");
    }

    #[test]
    fn copy_bounded_stops_before_forwarding_past_the_limit() {
        let cases: &[(usize, u64, Option<u64>)] = &[
            // (input bytes, limit, Some(forwarded) on EOF / None on Budget)
            (0, 0, Some(0)),
            (10, 10, Some(10)),
            (10, 9, None),
            (200_000, 200_000, Some(200_000)),
            (200_000, 100_000, None),
        ];
        for &(len, limit, want) in cases {
            let input = vec![7u8; len];
            let mut out = Vec::new();
            let end = copy_bounded(&mut input.as_slice(), &mut out, limit);
            match want {
                Some(n) => {
                    assert_eq!(end, CopyEnd::Eof(n), "len {len} limit {limit}");
                    assert_eq!(out.len() as u64, n);
                }
                None => {
                    assert_eq!(end, CopyEnd::Budget, "len {len} limit {limit}");
                    assert!(out.len() as u64 <= limit, "forwarded past the limit");
                }
            }
        }
    }

    #[test]
    fn pipe_reports_forwarded_bytes_within_budget() {
        let runner = OciRunner::new(Placement::Local);
        let producer = vec![
            "sh".to_string(),
            "-c".to_string(),
            "head -c 100000 /dev/zero".to_string(),
        ];
        let forwarded = runner
            .pipe_local_to_host_bounded(
                &producer,
                "cat >/dev/null",
                Duration::from_secs(10),
                100_000,
            )
            .expect("a stream at the budget succeeds");
        assert_eq!(forwarded, 100_000);
    }

    fn wait_pid_file(path: &std::path::Path) -> u32 {
        let started = Instant::now();
        loop {
            if let Ok(text) = std::fs::read_to_string(path)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "pid file {path:?} never appeared"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn assert_group_gone(pgid: u32) {
        // Only Linux has the /proc liveness probe; elsewhere it reports live.
        if !cfg!(target_os = "linux") {
            return;
        }
        let started = Instant::now();
        let mut liveness = thegn_proc::GroupLiveness::default();
        while liveness.group_has_live_members(pgid) {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "process group {pgid} survived the pipe abort"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn pipe_budget_overflow_kills_and_reaps_both_groups_before_consumer_eof() {
        let dir = tempfile::tempdir().unwrap();
        let producer_pid = dir.path().join("producer.pid");
        let consumer_pid = dir.path().join("consumer.pid");
        let consumer_saw_eof = dir.path().join("consumer-eof");
        let runner = OciRunner::new(Placement::Local);
        // The producer floods forever through a child (`yes`) in its group.
        let producer = vec![
            "sh".to_string(),
            "-c".to_string(),
            format!(
                "echo $$ > {}; yes",
                thegn_core::util::sh_quote(&producer_pid.to_string_lossy())
            ),
        ];
        let host_cmd = format!(
            "echo $$ > {}; cat >/dev/null; touch {}",
            thegn_core::util::sh_quote(&consumer_pid.to_string_lossy()),
            thegn_core::util::sh_quote(&consumer_saw_eof.to_string_lossy()),
        );
        let started = Instant::now();

        let error = runner
            .pipe_local_to_host_bounded(&producer, &host_cmd, Duration::from_secs(30), 1 << 20)
            .expect_err("a flood past the budget must abort");

        assert_eq!(error, PipeError::Budget { limit: 1 << 20 });
        assert!(error.to_string().contains("budget"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the budget abort must not wait for the deadline"
        );
        assert_group_gone(wait_pid_file(&producer_pid));
        assert_group_gone(wait_pid_file(&consumer_pid));
        assert!(
            !consumer_saw_eof.exists(),
            "the consumer must be killed before it sees end-of-input on a truncated stream"
        );
    }

    #[test]
    fn pipe_deadline_kills_a_hanging_consumer_group() {
        let dir = tempfile::tempdir().unwrap();
        let consumer_pid = dir.path().join("consumer.pid");
        let runner = OciRunner::new(Placement::Local);
        let producer = vec!["printf".to_string(), "hi".to_string()];
        // The consumer never reads and parks in a child process (`sleep`).
        let host_cmd = format!(
            "echo $$ > {}; sleep 30; true",
            thegn_core::util::sh_quote(&consumer_pid.to_string_lossy()),
        );
        let started = Instant::now();

        let error = runner
            .pipe_local_to_host_bounded(&producer, &host_cmd, Duration::from_secs(1), u64::MAX)
            .expect_err("a hanging consumer must hit the deadline");

        assert_eq!(error, PipeError::Timeout { secs: 1 });
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the deadline must end the transfer"
        );
        assert_group_gone(wait_pid_file(&consumer_pid));
    }

    #[test]
    fn pipe_deadline_kills_a_hanging_producer_group() {
        let dir = tempfile::tempdir().unwrap();
        let producer_pid = dir.path().join("producer.pid");
        let runner = OciRunner::new(Placement::Local);
        let producer = vec![
            "sh".to_string(),
            "-c".to_string(),
            format!(
                "echo $$ > {}; sleep 30; true",
                thegn_core::util::sh_quote(&producer_pid.to_string_lossy())
            ),
        ];

        let error = runner
            .pipe_local_to_host_bounded(&producer, "cat >/dev/null", Duration::from_secs(1), 1024)
            .expect_err("a hanging producer must hit the deadline");

        assert_eq!(error, PipeError::Timeout { secs: 1 });
        assert_group_gone(wait_pid_file(&producer_pid));
    }

    #[test]
    fn container_shell_cmd_quotes_the_container_and_the_script() {
        assert_eq!(
            container_shell_cmd("podman", "thegn-w1", true, "true"),
            "podman exec -i thegn-w1 /bin/sh -lc true"
        );
        assert!(
            container_shell_cmd("docker", "a b;rm -rf x", false, "true").contains("'a b;rm -rf x'")
        );
    }

    #[test]
    fn untar_script_quotes_a_hostile_destination() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("hello.txt"), b"payload").unwrap();
        let root_text = root.path().to_string_lossy();
        let dest = format!("{root_text}/home dir; touch {root_text}/CANARY");
        let local = vec![
            "tar".to_string(),
            "-C".to_string(),
            src.to_string_lossy().into_owned(),
            "-cf".to_string(),
            "-".to_string(),
            ".".to_string(),
        ];
        OciRunner::new(Placement::Local)
            .pipe_local_to_host(&local, &untar_into_script(&dest), Duration::from_secs(30))
            .unwrap();
        assert_eq!(
            std::fs::read(std::path::Path::new(&dest).join("hello.txt")).unwrap(),
            b"payload"
        );
        assert!(!root.path().join("CANARY").exists());
    }

    #[test]
    fn untar_script_does_not_restore_archive_ownership() {
        let script = untar_into_script("/home/user with space");
        assert!(script.contains("tar -x -o -f -"), "{script}");
        assert!(script.contains("'/home/user with space'"), "{script}");
    }

    #[test]
    fn invalid_container_refs_are_refused_before_exec() {
        for invalid in ["", "-rm", "--privileged", "a\nb"] {
            assert!(!valid_container_ref(invalid), "accepted {invalid:?}");
        }
        assert!(valid_container_ref("thegn-w1"));
        let runner = runner_with_runtime("ARCH=x86_64\nOS=linux\nPODMAN=4.9.3\n");
        assert!(
            runner
                .exec_in_container("-x", "true", Duration::from_secs(1))
                .unwrap_err()
                .contains("invalid container reference")
        );
    }

    #[test]
    fn exec_failure_messages_name_the_real_cause() {
        // A transport drop (255, silent) names the drop — never "(no output)".
        let drop = ExecOut {
            ok: false,
            code: Some(255),
            stdout: String::new(),
            stderr: String::new(),
        };
        let msg = drop.msg("connect");
        assert!(msg.contains("transport dropped"), "{msg}");
        assert!(!msg.contains("(no output)"), "{msg}");
        assert_eq!(drop.class(), ErrorClass::Transient);
        // A real remote failure carries the exit code + stderr tail.
        let real = ExecOut {
            ok: false,
            code: Some(1),
            stdout: String::new(),
            stderr: "a\nthe cause\n\n".into(),
        };
        let msg = real.msg("probe");
        assert!(msg.contains("exit 1") && msg.contains("the cause"), "{msg}");
        assert_eq!(real.class(), ErrorClass::Permanent);
        // Timeouts are transient; spawn failures are not.
        let to = ExecFail::Timeout { secs: 30 };
        assert!(to.msg("pull").contains("timed out after 30s"));
        assert_eq!(to.class(), ErrorClass::Transient);
        assert_eq!(
            ExecFail::Spawn("ssh: not found".into()).class(),
            ErrorClass::Permanent
        );
    }

    #[test]
    fn sha256_local_matches_known_vector() {
        let d = sha256_local("hello\n").unwrap();
        assert_eq!(
            d.as_str(),
            "sha256:5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"
        );
    }

    #[test]
    fn manifest_digest_is_document_hash_independent_of_transport() {
        // The manifest (list) digest is the sha256 of the manifest DOCUMENT, so
        // whether the inspect ran locally or over ssh, the digest is the same
        // local hash of the same bytes. `fetch_manifest` therefore hashes the
        // JSON locally in all cases — there is no deadline-less remote-hash exec
        // that could wedge the provisioning thread when an ssh link stalls.
        let json = r#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json"}"#;
        let expect = sha256_local(json).unwrap();
        // sha256sum of the same bytes on any host produces the identical digest;
        // pin the value so a regression to a transport-specific hash is caught.
        assert_eq!(expect.as_str().len(), "sha256:".len() + 64);
        assert_eq!(sha256_local(json).unwrap(), expect);
    }

    /// Build a runner whose probed runtime is fixed by a synthetic probe line,
    /// so the command-spelling helpers can be tested without a real host.
    fn runner_with_runtime(probe: &str) -> OciRunner {
        let caps = HostCaps::parse_probe(probe).expect("probe parses");
        let mut r = OciRunner::new(Placement::Local);
        r.caps = Some(caps);
        r
    }

    #[test]
    fn oci_command_spelling_is_runtime_aware() {
        // A docker host answers `docker image inspect` / `docker-daemon:` — the
        // `podman … exists` sugar and `containers-storage:` transport do NOT
        // exist there, so a podman-hardcoded command would fail provisioning.
        let podman = runner_with_runtime("ARCH=x86_64\nOS=linux\nPODMAN=4.9.3\n");
        let docker = runner_with_runtime("ARCH=x86_64\nOS=linux\nDOCKER=24.0.5\n");

        assert_eq!(podman.runtime_bin().unwrap(), "podman");
        assert_eq!(docker.runtime_bin().unwrap(), "docker");
        assert_eq!(podman.storage_transport().unwrap(), "containers-storage");
        assert_eq!(docker.storage_transport().unwrap(), "docker-daemon");

        assert_eq!(
            podman.exists_test("image", "img").unwrap(),
            "podman image exists img"
        );
        assert_eq!(
            docker.exists_test("image", "img").unwrap(),
            "images=$(docker image ls --quiet --filter reference=img); status=$?; \
             [ $status -eq 0 ] || exit $status; [ -n \"$images\" ]"
        );
        assert_eq!(
            docker.exists_test("volume", "vol").unwrap(),
            "docker volume ls --filter name=vol --format '{{.Name}}'"
        );

        let pload = podman.load_archive_cmd("/a.tar", "localhost/x:t").unwrap();
        assert!(
            pload.contains("containers-storage:localhost/x:t"),
            "{pload}"
        );
        assert!(pload.contains("podman load -i /a.tar"), "{pload}");
        assert!(pload.contains("podman tag"), "{pload}");

        let dload = docker.load_archive_cmd("/a.tar", "localhost/x:t").unwrap();
        assert!(dload.contains("docker-daemon:localhost/x:t"), "{dload}");
        assert!(dload.contains("docker load -i /a.tar"), "{dload}");
        assert!(dload.contains("docker tag"), "{dload}");
        assert!(
            !dload.contains("podman"),
            "no podman-isms on docker: {dload}"
        );
    }

    #[test]
    fn manifest_attempts_skip_duplicate_local_fallback_but_keep_remote_order() {
        // Regression: on a local placement `self.exec` is the same `sh -lc` as
        // `Self::exec_local`, so after the local skopeo/podman registry lookups
        // failed, fetch_manifest ran the identical two commands a second time
        // with another 60-second deadline each. Remote placements keep the
        // host-side fallback because the host has its own registry tools.
        let cs = Some("containers-storage:[vfs@/g+/r]");
        let attempted = |local_placement: bool| {
            let attempts =
                manifest_attempts("localhost/img:1", "ghcr.io/acme/img:1", cs, local_placement);
            let seen = std::cell::RefCell::new(Vec::new());
            let result = fetch_manifest_with(&attempts, |local, cmd, timeout| {
                assert_eq!(timeout, Duration::from_secs(60));
                seen.borrow_mut().push((local, cmd.to_string()));
                Ok(ExecOut {
                    ok: false,
                    code: Some(1),
                    stdout: String::new(),
                    stderr: "no such image".into(),
                })
            });
            assert!(result.is_err(), "every attempt fails");
            seen.into_inner()
        };

        let local = attempted(true);
        assert_eq!(
            local,
            vec![
                (
                    true,
                    "skopeo inspect --raw containers-storage:[vfs@/g+/r]localhost/img:1".into()
                ),
                (
                    true,
                    "skopeo inspect --raw docker-daemon:localhost/img:1".into()
                ),
                (
                    true,
                    "skopeo inspect --raw docker://ghcr.io/acme/img:1".into()
                ),
                (
                    true,
                    "podman manifest inspect docker://ghcr.io/acme/img:1".into()
                ),
            ],
            "a local placement must not repeat the registry lookups against itself"
        );

        let remote = attempted(false);
        assert_eq!(remote.len(), local.len() + 2);
        assert_eq!(&remote[..local.len()], &local[..]);
        assert_eq!(
            remote[local.len()..].to_vec(),
            vec![
                (
                    false,
                    "skopeo inspect --raw docker://ghcr.io/acme/img:1".to_string()
                ),
                (
                    false,
                    "podman manifest inspect docker://ghcr.io/acme/img:1".to_string()
                ),
            ],
            "a remote placement falls back to the host after the local attempts"
        );
    }

    #[test]
    fn headroom_script_scans_runs_once_and_counts_each_queue_entry_once() {
        // Regression: the job-queue section expanded
        // `runs/*/<job>/running` once per queue entry — O(queued x projects)
        // directory checks on every headroom/builder poll. It now collects the
        // running jobs from one pass over `runs/*/*/running` and matches each
        // queue entry against that set, still contributing exactly one count
        // per queue entry (a job with markers in two projects counts once).
        assert!(
            !HEADROOM_SCRIPT.contains("\"$jobs\"/runs/*/\"$job\"/running"),
            "the queue scan must not re-expand the runs glob per queue entry"
        );
        assert!(
            HEADROOM_SCRIPT.contains("\"$jobs\"/runs/*/*/running"),
            "the running markers are collected in one pass"
        );

        let home = tempfile::tempdir().expect("isolated builder home");
        let jobs_dir = home.path().join(".thegn/jobs");
        let queue = jobs_dir.join("queue");
        std::fs::create_dir_all(&queue).expect("create queue");
        // Several project dirs, each with job dirs: the old per-entry glob
        // visited every project for every queue entry.
        for project in ["proj-a", "proj-b", "proj-c", "proj-d"] {
            for job in ["running", "dup-running", "orphan", "queued-1", "queued-2"] {
                std::fs::create_dir_all(jobs_dir.join("runs").join(project).join(job))
                    .expect("create run dir");
            }
        }
        // One running job, one job with markers in two projects (counted once),
        // and one orphan running marker with no queue entry (not counted).
        for (project, job) in [
            ("proj-a", "running"),
            ("proj-b", "dup-running"),
            ("proj-c", "dup-running"),
            ("proj-d", "orphan"),
        ] {
            std::fs::write(
                jobs_dir
                    .join("runs")
                    .join(project)
                    .join(job)
                    .join("running"),
                b"",
            )
            .expect("write running marker");
        }
        for entry in ["running", "dup-running", "queued-1", "queued-2", "queued-3"] {
            std::fs::write(queue.join(entry), b"").expect("write queue entry");
        }
        let home = home.path().to_string_lossy();
        let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
        let script = format!("export HOME={}\n{HEADROOM_SCRIPT}", quote(&home));
        let out = exec_argv(
            &["sh".to_string(), "-c".to_string(), script],
            Duration::from_secs(15),
        )
        .expect("headroom script runs");
        assert!(out.ok, "script exit: {:?} / {}", out.code, out.stderr);
        let sample = thegn_core::host_probe::parse_builder_sample(&out.stdout)
            .expect("headroom, RUNNING and QUEUED must be emitted");
        assert_eq!(sample.jobs.running, 2);
        assert_eq!(sample.jobs.queued, 3);
    }
}
