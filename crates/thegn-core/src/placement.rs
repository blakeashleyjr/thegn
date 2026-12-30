//! Execution **placement** — *where* a worktree's processes run, decoupled from
//! *how* they're isolated (the sandbox [`Backend`](crate::sandbox::Backend)) and
//! *where* its files live (`DataMode`).
//!
//! This generalizes the old `Transport` (which only knew `Local | Remote(ssh)`):
//! a placement owns the **exec primitive** that wraps a backend's argv. Local is
//! a passthrough; SSH wraps with `ssh`/`mosh`; k8s wraps with `kubectl exec`; a
//! provider (Daytona, …) supplies an exec prefix resolved from its CLI/API.
//!
//! The composition in [`sandbox::enter_argv`](crate::sandbox::enter_argv) is:
//! `placement.interactive_argv( backend_enter_argv( wrap_script(inner) ) )` —
//! the inner backend wrap is unchanged; only the outer wrap is polymorphic.
//!
//! Invariant: `Local` remains a passthrough, while SSH keeps its target and
//! option ordering and sends remote scripts through the shared safe wrapper.

use crate::remote::{
    REMOTE_PATH_PRELUDE, control_mux, ssh_base_with, ssh_remote_command, ssh_remote_command_body,
};
use crate::util;
use sha2::{Digest, Sha256};

pub mod fleet_cost;

/// Compute a host-side dtach session id from the SSH connection and exact
/// backend command. It is never derived from a remote environment variable;
/// distinct SSH targets, worktrees and commands get distinct masters, while
/// identical commands through the same target still share a master.
fn dtach_session_id(ssh: &SshPlacement, raw_command: &str) -> String {
    fn field(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }

    let mut hasher = Sha256::new();
    // Preserve sockets made by earlier releases for the default SSH target.
    // Only customized connection targets need the expanded identity.
    let default_target = ssh.port == 22
        && ssh.ssh_config.is_none()
        && ssh.jump_host.is_none()
        && ssh.identity.is_none()
        && ssh.extra_args.is_empty();
    if default_target {
        hasher.update(ssh.host.as_bytes());
        hasher.update([0]);
        hasher.update(raw_command.as_bytes());
    } else {
        field(&mut hasher, ssh.host.as_bytes());
        field(&mut hasher, &ssh.port.to_be_bytes());
        field(&mut hasher, &[u8::from(ssh.forward_agent)]);
        field(
            &mut hasher,
            ssh.ssh_config.as_deref().unwrap_or("").as_bytes(),
        );
        field(
            &mut hasher,
            ssh.jump_host.as_deref().unwrap_or("").as_bytes(),
        );
        field(
            &mut hasher,
            ssh.identity.as_deref().unwrap_or("").as_bytes(),
        );
        for arg in &ssh.extra_args {
            field(&mut hasher, arg.as_bytes());
        }
        field(&mut hasher, raw_command.as_bytes());
    }
    let digest = hasher.finalize();
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Start of every line the remote launch script prints when it refuses to
/// start an SSH pane. `agent run --wait` reads it in the output tail, because
/// the transport can lose the script's exit code (THE-3121).
pub const PANE_REFUSED_PREFIX: &str = "thegn: refusing to start this ssh pane";

/// Exit code of the remote launch script when it refuses to start a pane.
pub const PANE_REFUSED_EXIT: i32 = 125;

/// Warning printed when an SSH pane cannot launch because the host has no
/// usable dtach (missing, or its socket dir can't be made safe). Starts with
/// [`PANE_REFUSED_PREFIX`].
pub fn dtach_missing_warning() -> &'static str {
    concat!(
        "thegn: refusing to start this ssh pane: no usable dtach on this host. ",
        "Install dtach (brew install dtach / apt install dtach), or install mosh-server ",
        "and use mosh transport to keep it alive. ",
        "Ensure dtach is on the non-interactive SSH PATH."
    )
}

/// [`dtach_missing_warning`] for a pane behind a jump host, where mosh is no
/// remedy. Starts with [`PANE_REFUSED_PREFIX`] too.
fn dtach_missing_jump_host_warning() -> &'static str {
    concat!(
        "thegn: refusing to start this ssh pane: no usable dtach on this host. ",
        "Install dtach (brew install dtach / apt install dtach). ",
        "Ensure dtach is on the non-interactive SSH PATH."
    )
}

/// Build the remote `sh -lc` script with the shared PATH prelude first, so
/// Homebrew and Nix binaries are found without profile setup. Use dtach when
/// present, else refuse a plain SSH launch; a fallback from mosh uses the same
/// refusal path.
fn remote_launch_script(kind: TransportKind, session_id: &str, raw: &str) -> String {
    remote_launch_script_with(kind, session_id, raw, dtach_missing_warning())
}

/// [`remote_launch_script`] with the text a refused SSH pane prints.
fn remote_launch_script_with(
    kind: TransportKind,
    session_id: &str,
    raw: &str,
    refusal: &str,
) -> String {
    let fallback = match kind {
        TransportKind::Ssh => {
            format!("printf '%s\\n' '{refusal}' >&2; exit {PANE_REFUSED_EXIT}")
        }
        TransportKind::Mosh => format!("exec {raw}"),
    };
    format!(
        "{REMOTE_PATH_PRELUDE}if command -v dtach >/dev/null 2>&1 && d=\"${{XDG_RUNTIME_DIR:-$HOME/.cache}}/thegn/dtach\" && (umask 077; mkdir -p \"$d\") && [ -d \"$d\" ] && [ ! -L \"$d\" ] && [ -O \"$d\" ] && chmod 700 \"$d\"; then exec dtach -A \"$d/{session_id}\" -E -z -r winch {raw}; else {fallback}; fi"
    )
}

/// Shown where a configured (or default) mosh transport is replaced by ssh.
pub const JUMP_HOST_SSH_NOTE: &str =
    "panes use ssh, not mosh: jump_host cannot carry mosh's UDP session";

/// Interactive-pane transport for an SSH placement. The control plane always
/// uses plain ssh (mosh can't pipe non-interactive commands); only the pane
/// honours `Mosh`, and only without a jump host (see
/// [`SshPlacement::pane_transport`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Ssh,
    Mosh,
}

/// Prefix of every notice the mosh pane wrapper prints before falling back to
/// ssh, so crash reporting can skip them and name the real error instead.
pub const MOSH_NOTICE_PREFIX: &str = "thegn: mosh";

/// Shown when the remote host has no `mosh-server`; names the fix.
pub const MOSH_SERVER_MISSING_NOTICE: &str = "thegn: mosh-server is not installed on the remote \
     host; install mosh there (Debian/Ubuntu: apt install mosh; Fedora: dnf install mosh; \
     macOS: brew install mosh; Nix: nixpkgs#mosh) or set transport = \"ssh\". Continuing over ssh.";

/// Shown when mosh's ssh bootstrap never got a server startup message.
pub const MOSH_STARTUP_FAILED_NOTICE: &str =
    "thegn: mosh could not start a server on the remote host; continuing over ssh.";

/// Case-insensitive stderr markers of a missing remote `mosh-server` (bash,
/// dash and zsh wordings).
const MOSH_SERVER_MISSING_MARKERS: &[&str] = &[
    "mosh-server: command not found",
    "mosh-server: not found",
    "command not found: mosh-server",
];

/// Case-insensitive stderr marker of any failed mosh bootstrap.
const MOSH_STARTUP_FAILED_MARKERS: &[&str] = &["did not find mosh server startup message"];

/// Why a mosh pane exited non-zero, from its captured stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoshFailure {
    /// The remote host has no `mosh-server`.
    ServerMissing,
    /// The ssh bootstrap ran but mosh-server never reported a session.
    StartupFailed,
    /// Anything else (including a session that ended badly) — no fallback.
    Other,
}

/// Classify mosh's stderr. The pane wrapper script (`mosh_fallback_script`)
/// greps for the same markers; this is its pure, unit-tested mirror.
pub fn classify_mosh_failure(stderr: &str) -> MoshFailure {
    let lower = stderr.to_ascii_lowercase();
    let hit = |markers: &[&str]| markers.iter().any(|m| lower.contains(m));
    if hit(MOSH_SERVER_MISSING_MARKERS) {
        MoshFailure::ServerMissing
    } else if hit(MOSH_STARTUP_FAILED_MARKERS) {
        MoshFailure::StartupFailed
    } else {
        MoshFailure::Other
    }
}

/// The one-line notice printed before the ssh fallback, or `None` when the
/// failure does not fall back (the pane exits with mosh's own status).
pub fn mosh_fallback_notice(failure: MoshFailure) -> Option<&'static str> {
    match failure {
        MoshFailure::ServerMissing => Some(MOSH_SERVER_MISSING_NOTICE),
        MoshFailure::StartupFailed => Some(MOSH_STARTUP_FAILED_NOTICE),
        MoshFailure::Other => None,
    }
}

/// Whether a mosh pane that exited (`exit_ok`) with `stderr` re-runs over ssh:
/// only when mosh never started a session, so a real session that ended is not
/// silently replaced by a fresh ssh shell.
pub fn mosh_falls_back_to_ssh(exit_ok: bool, stderr: &str) -> bool {
    !exit_ok && mosh_fallback_notice(classify_mosh_failure(stderr)).is_some()
}

/// Local `sh -c` body wrapping a mosh pane (the mosh argv is `"$@"`): capture
/// mosh's stderr, and when mosh could not start on the remote host replay that
/// diagnostic, print one notice line and `exec` the plain-ssh pane instead.
/// Mirrors [`mosh_falls_back_to_ssh`].
fn mosh_fallback_script(ssh_fallback: &[String]) -> String {
    let greps = |markers: &[&str]| {
        markers
            .iter()
            .map(|m| format!("-e {}", util::sh_quote(m)))
            .collect::<Vec<_>>()
            .join(" ")
    };
    format!(
        "f=$(mktemp \"${{TMPDIR:-/tmp}}/thegn-mosh.XXXXXX\" 2>/dev/null) || exec \"$@\"\n\
         trap 'rm -f \"$f\"' EXIT\n\
         trap 'exit 129' HUP\n\
         trap 'exit 130' INT\n\
         trap 'exit 143' TERM\n\
         \"$@\" 2>\"$f\"\n\
         rc=$?\n\
         [ \"$rc\" -eq 0 ] && exit 0\n\
         cat \"$f\" >&2\n\
         if grep -qiF {missing} \"$f\"; then n={missing_notice}\n\
         elif grep -qiF {startup} \"$f\"; then n={startup_notice}\n\
         else exit \"$rc\"; fi\n\
         rm -f \"$f\"\n\
         trap - EXIT\n\
         printf '%s\\n' \"$n\" >&2\n\
         exec {fallback}\n",
        missing = greps(MOSH_SERVER_MISSING_MARKERS),
        startup = greps(MOSH_STARTUP_FAILED_MARKERS),
        missing_notice = util::sh_quote(MOSH_SERVER_MISSING_NOTICE),
        startup_notice = util::sh_quote(MOSH_STARTUP_FAILED_NOTICE),
        fallback = util::sh_join(ssh_fallback),
    )
}

/// Outcome of a runtime (container-backend) presence probe. `Present`/`Absent`
/// are *definite* answers about the binary; `Unreachable` means the transport
/// (ssh) failed, so we learned **nothing** about what runtimes exist and MUST
/// NOT treat it as `Absent` — doing so silently degrades a reachable remote to
/// `Backend::None` (and ships a `cd <local-path>` to the remote shell).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeProbe {
    Present,
    Absent,
    Unreachable,
}

/// Sentinels the remote *login shell* prints to stdout so we can tell "the
/// remote actually ran the probe" (present/absent) from "ssh never got there"
/// (no sentinel at all). Deliberately unusual so a login banner can't collide.
pub(crate) const PROBE_HIT: &str = "__TG_HAVE__";
pub(crate) const PROBE_MISS: &str = "__TG_MISS__";

/// Pure classification of a remote probe from its `(exit_code, stdout)`. Kept
/// free of any subprocess so it is unit-tested under the core coverage gate.
///
/// - ssh connection failure (exit 255) or a spawn error (`None`) ⇒ `Unreachable`.
/// - `PROBE_HIT` on stdout ⇒ `Present`; `PROBE_MISS` (and no hit) ⇒ `Absent`.
/// - neither sentinel ⇒ `Unreachable`: the remote shell never emitted our marker
///   (mangled login profile, killed connection), so we can't claim `Absent`.
///
/// Uses `contains` (not equality) to tolerate login-shell banner noise on stdout.
pub(crate) fn classify_probe(exit_code: Option<i32>, stdout: &str) -> RuntimeProbe {
    match exit_code {
        Some(255) | None => return RuntimeProbe::Unreachable,
        _ => {}
    }
    if stdout.contains(PROBE_HIT) {
        RuntimeProbe::Present
    } else if stdout.contains(PROBE_MISS) {
        RuntimeProbe::Absent
    } else {
        RuntimeProbe::Unreachable
    }
}

/// An SSH (or mosh-over-ssh) placement. The first four fields reproduce the old
/// `Remote`; the rest are per-environment SSH knobs (empty/`None` for a worktree
/// whose target was derived from its `GitLoc`, which keeps argv identical).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshPlacement {
    pub host: String,
    pub port: u16,
    pub forward_agent: bool,
    pub kind: TransportKind,
    /// `ssh -F <path>` — a dedicated ssh config file for this environment.
    pub ssh_config: Option<String>,
    /// `ssh -J <host>` — a ProxyJump bastion.
    pub jump_host: Option<String>,
    /// `ssh -i <path>` — an explicit identity file.
    pub identity: Option<String>,
    /// Extra raw ssh args appended verbatim (advanced escape hatch).
    pub extra_args: Vec<String>,
}

impl SshPlacement {
    /// A plain target (no extra knobs) — the shape produced from a `GitLoc`.
    pub fn plain(host: String, port: u16, forward_agent: bool, kind: TransportKind) -> Self {
        SshPlacement {
            host,
            port,
            forward_agent,
            kind,
            ssh_config: None,
            jump_host: None,
            identity: None,
            extra_args: Vec::new(),
        }
    }

    /// The transport an interactive pane on this placement really uses.
    ///
    /// A jump host carries mosh's ssh bootstrap but not its UDP session, so a
    /// target that is only reachable through one always gets plain ssh.
    pub fn pane_transport(&self) -> TransportKind {
        if self.jump_host.is_some() {
            TransportKind::Ssh
        } else {
            self.kind
        }
    }

    /// Why the pane does not use the configured mosh transport, if it does not.
    pub fn pane_transport_note(&self) -> Option<&'static str> {
        (self.kind != self.pane_transport()).then_some(JUMP_HOST_SSH_NOTE)
    }

    /// The pane's remote launch script, with a refusal that names only remedies
    /// this placement can use.
    fn launch_script(&self, kind: TransportKind, session_id: &str, raw: &str) -> String {
        let refusal = if self.jump_host.is_some() {
            dtach_missing_jump_host_warning()
        } else {
            dtach_missing_warning()
        };
        remote_launch_script_with(kind, session_id, raw, refusal)
    }

    /// Host spelling for file-transfer operands, which use `host:path` and
    /// therefore need brackets around an IPv6 literal.
    pub fn file_transfer_host(&self) -> String {
        let (user, host) = match self.host.rsplit_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, self.host.as_str()),
        };
        if host.starts_with('[') && host.ends_with(']') {
            return self.host.clone();
        }
        if host.parse::<std::net::Ipv6Addr>().is_ok() {
            return match user {
                Some(user) => format!("{user}@[{host}]"),
                None => format!("[{host}]"),
            };
        }
        self.host.clone()
    }

    /// The connection-sharing key: every field that decides which ssh master
    /// this placement may use.
    pub fn mux_key(&self) -> crate::remote::MuxKey<'_> {
        crate::remote::MuxKey {
            host: &self.host,
            port: self.port,
            ssh_config: self.ssh_config.as_deref(),
            identity: self.identity.as_deref(),
            jump_host: self.jump_host.as_deref(),
            extra_args: &self.extra_args,
        }
    }

    /// The multiplexed ssh argv prefix (without host). `batch` selects the
    /// control plane (BatchMode) vs the interactive pane — see [`ssh_base_with`].
    /// Extra knobs are appended only when set.
    pub fn ssh_base(&self, batch: bool) -> Vec<String> {
        let mux = control_mux(&self.mux_key());
        self.ssh_base_mux(batch, self.forward_agent, &mux)
    }

    fn ssh_base_mux(
        &self,
        batch: bool,
        forward_agent: bool,
        mux: &crate::remote::ControlMux,
    ) -> Vec<String> {
        let mut v = ssh_base_with(self.port, forward_agent, batch, mux);
        if let Some(cfg) = &self.ssh_config {
            v.push("-F".into());
            v.push(cfg.clone());
        }
        if let Some(j) = &self.jump_host {
            v.push("-J".into());
            v.push(j.clone());
        }
        if let Some(id) = &self.identity {
            v.push("-i".into());
            v.push(id.clone());
        }
        v.extend(self.extra_args.iter().cloned());
        v
    }

    /// Build an SSH stdio bridge to a service bound to the remote host's
    /// loopback. The client-side listener owns the local endpoint; this argv
    /// only opens the selected remote TCP destination.
    pub fn tcp_forward_argv(&self, remote_port: u16) -> Vec<String> {
        // Private preview starts can run on the host event loop. Avoid
        // `ssh_base`, whose ControlMaster setup may create the run directory.
        let mut argv = crate::remote::ssh_base(self.port, self.forward_agent, true);
        if let Some(cfg) = &self.ssh_config {
            argv.push("-F".into());
            argv.push(cfg.clone());
        }
        if let Some(jump_host) = &self.jump_host {
            argv.push("-J".into());
            argv.push(jump_host.clone());
        }
        if let Some(identity) = &self.identity {
            argv.push("-i".into());
            argv.push(identity.clone());
        }
        argv.extend(self.extra_args.iter().cloned());
        argv.push("-W".into());
        argv.push(format!("127.0.0.1:{remote_port}"));
        argv.push(self.host.clone());
        argv
    }

    /// Wrap a backend argv for the interactive pane (mosh or ssh -t).
    fn interactive_wrap(&self, backend_argv: &[String]) -> Vec<String> {
        // dtach wrappers to preserve network persistence without multiplexer
        // corruption (allows sixel/kitty inline images over SSH).
        // -A: attach or create. -E: disable the detach character. -z: disable
        // suspend. -r winch: redraw on window-size changes.

        // Build the remote command with this transport's persistence behavior.
        let raw = util::sh_join(backend_argv);
        let session_id = dtach_session_id(self, &raw);
        let transport = self.pane_transport();
        let remote_cmd = self.launch_script(transport, &session_id, &raw);

        match transport {
            TransportKind::Mosh => {
                let ssh = util::sh_join(&self.ssh_base(false));
                let ssh_remote_cmd = remote_launch_script(TransportKind::Ssh, &session_id, &raw);
                // The mosh argv rides as the wrapper's positional args ("$@"),
                // so it stays a contiguous suffix ending in the remote command.
                let fallback = self.ssh_tty_argv(&ssh_remote_cmd);
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    mosh_fallback_script(&fallback),
                    "thegn-mosh".into(),
                    "mosh".into(),
                    format!("--ssh={ssh}"),
                    self.host.clone(),
                    "--".into(),
                    "/bin/sh".into(),
                    "-c".into(),
                    ssh_remote_command_body(&util::sh_join(&[
                        "/bin/sh".into(),
                        "-lc".into(),
                        remote_cmd,
                    ])),
                ]
            }
            TransportKind::Ssh => self.ssh_tty_argv(&remote_cmd),
        }
    }

    /// `ssh -t host -- /bin/sh -lc <remote_cmd>`: the plain-ssh interactive pane,
    /// also the fallback when mosh cannot start on the remote host.
    fn ssh_tty_argv(&self, remote_cmd: &str) -> Vec<String> {
        let mut v = self.ssh_base(false);
        v.push("-t".into());
        v.push(self.host.clone());
        v.push("--".into());
        // ssh appends the remaining argv space-joined and hands the result to
        // the remote login shell. Keep the real command behind the shared
        // wrapper so that shell only parses a fixed, ASCII-safe command.
        v.push(ssh_remote_command(&util::sh_join(&[
            "/bin/sh".to_string(),
            "-lc".to_string(),
            remote_cmd.to_string(),
        ])));
        v
    }

    /// Wrap an argv for a non-interactive control-plane call (always ssh batch).
    /// The shared PATH prelude comes first: a non-interactive ssh session on
    /// macOS has no Homebrew on PATH, so a runtime the probe found there would
    /// otherwise be missing for the next inspect or run.
    fn control_wrap(&self, argv: &[String]) -> Vec<String> {
        let mut v = self.ssh_base(true);
        v.push(self.host.clone());
        v.push("--".into());
        v.push(ssh_remote_command(&format!(
            "{REMOTE_PATH_PRELUDE}{}",
            util::sh_join(argv)
        )));
        v
    }

    /// Stable identity of this transport target. A private preview forward is
    /// bound to it: when the placement is re-pointed (another host, port,
    /// bastion or ssh config) the key changes and the old forward is stale.
    pub fn generation_key(&self) -> String {
        let mut hasher = Sha256::new();
        let port = self.port.to_string();
        let kind = format!("{:?}", self.kind);
        let mut values = vec![
            self.host.as_str(),
            port.as_str(),
            self.jump_host.as_deref().unwrap_or(""),
            self.ssh_config.as_deref().unwrap_or(""),
            self.identity.as_deref().unwrap_or(""),
            kind.as_str(),
        ];
        values.extend(self.extra_args.iter().map(String::as_str));
        for value in values {
            hasher.update((value.len() as u64).to_be_bytes());
            hasher.update(value.as_bytes());
        }
        let digest = hasher.finalize();
        digest[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// argv for a point-to-point private preview forward:
    /// `127.0.0.1:<local_port>` on the client to `127.0.0.1:<remote_port>` on the
    /// workspace host. The listener is always client-loopback, the forward owns
    /// its own ssh process (no shared control master, no agent forwarding, no
    /// interactive prompts), and it carries raw TCP only: HTTP, WebSocket
    /// upgrades and HMR pass through unmodified.
    pub fn preview_forward_argv(&self, local_port: u16, remote_port: u16) -> Vec<String> {
        let mux = crate::remote::ControlMux::Off(crate::remote::MuxOffReason::NoHost);
        // Preview children must remain foreground-owned and carry the private
        // forward below. SSH configuration may add other forwards. Keep placement
        // connection selectors, but do not inherit the advanced raw-argv escape
        // hatch: it can add public forwards, background the child, or override
        // ownership settings.
        let mut v = ssh_base_with(self.port, false, true, &mux);
        if let Some(cfg) = &self.ssh_config {
            v.push("-F".into());
            v.push(cfg.clone());
        }
        if let Some(j) = &self.jump_host {
            v.push("-J".into());
            v.push(j.clone());
        }
        if let Some(id) = &self.identity {
            v.push("-i".into());
            v.push(id.clone());
        }
        v.extend([
            "-N".into(),
            "-o".into(),
            "ExitOnForwardFailure=yes".into(),
            "-o".into(),
            "ForkAfterAuthentication=no".into(),
            "-o".into(),
            "ControlMaster=no".into(),
            "-o".into(),
            "ControlPath=none".into(),
            "-o".into(),
            "ForwardAgent=no".into(),
            "-L".into(),
            format!("127.0.0.1:{local_port}:127.0.0.1:{remote_port}"),
            self.host.clone(),
        ]);
        v
    }

    /// argv to sshfs-mount the host's `remote_path` at the local `mountpoint`
    /// (the `DataMode::Sshfs` data mode). `reconnect` + keepalive keep the mount
    /// alive across flaky links; the identity/port carry over from the placement.
    pub fn sshfs_mount_argv(&self, remote_path: &str, mountpoint: &str) -> Vec<String> {
        let mut v = vec![
            "sshfs".to_string(),
            format!("{}:{remote_path}", self.file_transfer_host()),
            mountpoint.to_string(),
        ];
        if self.port != 22 {
            v.push("-p".into());
            v.push(self.port.to_string());
        }
        v.extend([
            "-o".into(),
            "reconnect".into(),
            "-o".into(),
            "ServerAliveInterval=15".into(),
            "-o".into(),
            "ServerAliveCountMax=3".into(),
        ]);
        if let Some(id) = &self.identity {
            v.push("-o".into());
            v.push(format!("IdentityFile={id}"));
        }
        v
    }

    /// argv to unmount a previously sshfs-mounted `mountpoint`.
    pub fn sshfs_unmount_argv(mountpoint: &str) -> Vec<String> {
        vec!["fusermount3".into(), "-u".into(), mountpoint.to_string()]
    }
}

/// A Kubernetes placement: processes run inside a pod via `kubectl exec`. The
/// pod itself is the isolation boundary, so the sandbox backend is typically
/// `none`. Carries the lifecycle inputs (`pod_template`/`image`) so it can both
/// build the exec argv and spawn/tear down the pod ([`Placement::ensure`]).
#[derive(Debug, Clone)]
pub struct K8sPlacement {
    pub kubectl: String,
    pub context: Option<String>,
    pub namespace: Option<String>,
    /// Resolved pod name, optionally written as `pod/<name>` or `pods/<name>`.
    pub pod: String,
    /// Optional container within the pod (`-c`).
    pub container: Option<String>,
    /// A manifest applied to spawn the pod (`kubectl apply -f`); idempotent.
    pub pod_template: Option<String>,
    /// Image for a template-less pod (`kubectl run <pod> --image=…`).
    pub image: Option<String>,
}

impl K8sPlacement {
    /// The bare pod name. `pod` may be written in kubectl's `pod/<name>` (or
    /// `pods/<name>`) resource form, which `kubectl exec` accepts as-is but
    /// `run`, `delete pod` and the `pod/…` operands built below do not: they
    /// would see `pod/pod/<name>`.
    fn pod_name(&self) -> &str {
        self.pod
            .strip_prefix("pods/")
            .or_else(|| self.pod.strip_prefix("pod/"))
            .unwrap_or(&self.pod)
    }

    /// Whether `name` is a valid Kubernetes pod name (a DNS-1123 subdomain).
    /// Used before passing a name bare to `kubectl run` and before splitting a
    /// pod target into separate argv operands; a flag-like or otherwise
    /// invalid name must never turn into an option.
    pub(crate) fn valid_pod_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 253
            && name.split('.').all(|label| {
                let bytes = label.as_bytes();
                !bytes.is_empty()
                    && bytes.len() <= 63
                    && bytes[0].is_ascii_alphanumeric()
                    && bytes[bytes.len() - 1].is_ascii_alphanumeric()
                    && bytes.iter().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-'
                    })
            })
    }

    /// A single `pod/<name>` resource operand safe from option interpretation.
    /// Keeping the resource in one argv token means even a value like `--all`
    /// cannot be parsed as a flag.
    fn pod_resource(&self) -> String {
        format!("pod/{}", self.pod_name())
    }

    fn base(&self) -> Vec<String> {
        let mut v = vec![self.kubectl.clone()];
        if let Some(c) = &self.context {
            v.push("--context".into());
            v.push(c.clone());
        }
        if let Some(n) = &self.namespace {
            v.push("--namespace".into());
            v.push(n.clone());
        }
        v
    }

    /// argv that spawns/ensures the pod, or `None` when the pod is assumed to
    /// pre-exist (no `pod_template`/`image`). `apply` is idempotent; `run`
    /// tolerates an existing pod via `--field-manager` semantics + the caller's
    /// best-effort handling.
    pub fn ensure_argv(&self) -> Option<Vec<String>> {
        let mut v = self.base();
        if let Some(tpl) = &self.pod_template {
            v.extend(["apply".into(), "-f".into(), tpl.clone()]);
            Some(v)
        } else if let Some(img) = &self.image {
            let name = self.pod_name();
            if !Self::valid_pod_name(name) {
                // Never pass a flag-like or invalid name bare to `kubectl run`.
                return None;
            }
            v.extend([
                "run".into(),
                name.to_string(),
                format!("--image={img}"),
                "--restart=Never".into(),
                "--command".into(),
                "--".into(),
                "sleep".into(),
                "infinity".into(),
            ]);
            Some(v)
        } else {
            None
        }
    }

    /// argv that blocks until the pod reports `Ready`.
    pub fn wait_argv(&self) -> Vec<String> {
        let mut v = self.base();
        v.extend([
            "wait".into(),
            "--for=condition=Ready".into(),
            format!("pod/{}", self.pod_name()),
            "--timeout=120s".into(),
        ]);
        v
    }

    /// argv that tears the pod down (deletes the manifest, or the named pod).
    pub fn teardown_argv(&self) -> Vec<String> {
        let mut v = self.base();
        match &self.pod_template {
            Some(tpl) => v.extend([
                "delete".into(),
                "-f".into(),
                tpl.clone(),
                "--ignore-not-found".into(),
            ]),
            None => {
                if !self.pod.starts_with("pod/")
                    && !self.pod.starts_with("pods/")
                    && Self::valid_pod_name(&self.pod)
                {
                    v.extend([
                        "delete".into(),
                        "pod".into(),
                        self.pod.clone(),
                        "--ignore-not-found".into(),
                    ]);
                } else {
                    // Keep one resource operand (`pod/--all`, `pods/tg`, …) so
                    // kubectl cannot parse the pod target as an option.
                    v.extend([
                        "delete".into(),
                        self.pod_resource(),
                        "--ignore-not-found".into(),
                    ]);
                }
            }
        }
        v
    }

    /// argv that forwards a `local:remote` (or bare `port`) spec from the pod to
    /// localhost — the "remote access" feature for k8s envs.
    pub fn port_forward_argv(&self, spec: &str) -> Vec<String> {
        let mut v = self.base();
        v.extend([
            "port-forward".into(),
            format!("pod/{}", self.pod_name()),
            spec.to_string(),
        ]);
        v
    }

    fn exec_wrap(&self, argv: &[String], interactive: bool) -> Vec<String> {
        let mut v = self.base();
        v.push("exec".into());
        v.push(if interactive {
            "-it".into()
        } else {
            "-i".into()
        });
        let pod = if self.pod.starts_with('-') {
            self.pod_resource()
        } else {
            self.pod.clone()
        };
        v.push(pod);
        if let Some(c) = &self.container {
            v.push("-c".into());
            v.push(c.clone());
        }
        v.push("--".into());
        v.push("/bin/sh".into());
        v.push("-lc".into());
        v.push(util::sh_join(argv));
        v
    }
}

/// A provider-managed placement (Daytona, Codespaces, …). The provider resolves
/// a sandbox to an exec prefix — either a CLI (`daytona ssh <id> --`) or an ssh
/// argv. The interactive/control distinction lets a provider use a PTY-capable
/// command for the pane and a batch command for control-plane probes.
#[derive(Debug, Clone)]
pub struct ProviderPlacement {
    /// Provider id, e.g. `"daytona"` — for status display and teardown routing.
    pub provider: String,
    /// Opaque sandbox/environment id (for status + lifecycle).
    pub id: String,
    /// Argv prefix for the interactive pane (a PTY-capable exec command).
    pub interactive_prefix: Vec<String>,
    /// Argv prefix for non-interactive control-plane calls.
    pub control_prefix: Vec<String>,
    /// Full argv to create/start the sandbox (empty ⇒ assumed pre-created).
    pub up_command: Vec<String>,
    /// Full argv to destroy/stop the sandbox (empty ⇒ no teardown).
    pub down_command: Vec<String>,
}

/// A typed reason a placement cannot provide the requested transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportRefusal {
    AgentOnly { environment: String },
    MissingProviderTransport { provider: String, id: String },
}

impl std::fmt::Display for TransportRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AgentOnly { environment } => write!(
                f,
                "{environment} runs cloud workers only; use `thegn worker spawn --env {environment}`"
            ),
            Self::MissingProviderTransport { provider, id } => write!(
                f,
                "provider env `{provider}:{id}` has no remote exec transport (no exec_command and no built-in bridge)"
            ),
        }
    }
}

impl ProviderPlacement {
    /// Whether this placement can actually reach its sandbox: BOTH the
    /// interactive and control prefixes are non-empty. An empty prefix would
    /// make `Self::wrap` produce a bare `/bin/sh -lc …` — a HOST shell.
    pub fn has_transport(&self) -> bool {
        !self.interactive_prefix.is_empty() && !self.control_prefix.is_empty()
    }

    fn wrap(prefix: &[String], argv: &[String]) -> Vec<String> {
        let mut v = prefix.to_vec();
        v.push("/bin/sh".into());
        v.push("-lc".into());
        v.push(util::sh_join(argv));
        v
    }
}

/// The resolved runtime placement for a worktree's processes.
#[derive(Debug, Clone)]
pub enum Placement {
    Local,
    Ssh(SshPlacement),
    K8s(K8sPlacement),
    Provider(ProviderPlacement),
    AgentOnly {
        provider: String,
        environment: String,
    },
}

/// A placement family without a client-side TCP forwarding adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardUnsupported {
    pub placement: String,
}

impl std::fmt::Display for ForwardUnsupported {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} placement does not support private TCP forwarding",
            self.placement
        )
    }
}

impl std::error::Error for ForwardUnsupported {}

impl Placement {
    /// Local placement runs argv directly with no wrapping.
    pub fn is_local(&self) -> bool {
        matches!(self, Placement::Local)
    }

    /// A managed-provider placement (sprite/machine0/…). Its content lives in
    /// the sandbox, so a locally-resolved [`GitLoc`](crate::remote::GitLoc)
    /// means the placement degraded to the host (provider unavailable +
    /// failover). Unlike ssh/k8s, a provider never keeps content local.
    pub fn is_provider(&self) -> bool {
        matches!(self, Placement::Provider(_) | Placement::AgentOnly { .. })
    }

    /// Whether a non-interactive control call forwards its stdin to the
    /// command running on the placement.
    pub fn control_forwards_stdin(&self) -> bool {
        matches!(self, Placement::Ssh(_) | Placement::K8s(_))
    }

    /// Why this placement cannot provide shell transport. Callers must refuse
    /// before provisioning, process spawning, or network I/O.
    pub fn transport_refusal(&self) -> Option<TransportRefusal> {
        match self {
            Placement::Provider(p) if !p.has_transport() => {
                Some(TransportRefusal::MissingProviderTransport {
                    provider: p.provider.clone(),
                    id: p.id.clone(),
                })
            }
            Placement::AgentOnly { environment, .. } => Some(TransportRefusal::AgentOnly {
                environment: environment.clone(),
            }),
            _ => None,
        }
    }

    /// The transport/provider *family* only — no host/id — for terse chrome
    /// (e.g. the center tab bar): `local`, `ssh`, `mosh`, `k8s`, or the provider
    /// id (`sprite`, `daytona`, …). See [`Placement::label`] for the full detail.
    pub fn kind(&self) -> String {
        match self {
            Placement::Local => "local".into(),
            Placement::Ssh(s) => match s.pane_transport() {
                TransportKind::Mosh => "mosh".into(),
                TransportKind::Ssh => "ssh".into(),
            },
            Placement::K8s(_) => "k8s".into(),
            Placement::Provider(p) => p.provider.clone(),
            Placement::AgentOnly { provider, .. } => provider.clone(),
        }
    }

    /// A short, human-readable label for status surfaces (sidebar/panel).
    pub fn label(&self) -> String {
        match self {
            Placement::Local => "local".into(),
            Placement::Ssh(s) => match s.pane_transport() {
                TransportKind::Mosh => format!("mosh:{}", s.host),
                TransportKind::Ssh => format!("ssh:{}", s.host),
            },
            Placement::K8s(k) => match &k.namespace {
                Some(ns) => format!("k8s:{ns}/{}", k.pod),
                None => format!("k8s:{}", k.pod),
            },
            Placement::Provider(p) => format!("{}:{}", p.provider, p.id),
            Placement::AgentOnly { environment, .. } => environment.clone(),
        }
    }

    /// Wrap a backend argv for the interactive pane.
    pub fn interactive_argv(&self, backend_argv: &[String]) -> Vec<String> {
        match self {
            Placement::Local => backend_argv.to_vec(),
            Placement::Ssh(s) => s.interactive_wrap(backend_argv),
            Placement::K8s(k) => k.exec_wrap(backend_argv, true),
            Placement::Provider(p) => ProviderPlacement::wrap(&p.interactive_prefix, backend_argv),
            Placement::AgentOnly { .. } => Vec::new(),
        }
    }

    /// Wrap an argv for a non-interactive control-plane call (probes, container
    /// lifecycle). Local returns it unchanged.
    pub fn control_argv(&self, argv: &[String]) -> Vec<String> {
        match self {
            Placement::Local => argv.to_vec(),
            Placement::Ssh(s) => s.control_wrap(argv),
            Placement::K8s(k) => k.exec_wrap(argv, false),
            Placement::Provider(p) => ProviderPlacement::wrap(&p.control_prefix, argv),
            Placement::AgentOnly { .. } => Vec::new(),
        }
    }

    /// Build a byte-stream bridge to a service on the selected placement's
    /// loopback, when that placement has an adapter.
    pub fn tcp_forward_argv(&self, remote_port: u16) -> Result<Vec<String>, ForwardUnsupported> {
        match self {
            Placement::Ssh(ssh) => Ok(ssh.tcp_forward_argv(remote_port)),
            _ => Err(ForwardUnsupported {
                placement: self.kind(),
            }),
        }
    }

    /// The control-plane argv that probes for `bin` on a remote placement,
    /// with the shared PATH prelude first so Homebrew and Nix binaries are
    /// found without profile setup.
    /// Probes through a *login* shell (`sh -lc`), like the interactive pane and
    /// the host provisioning commands: a login profile can add runtime
    /// directories the prelude does not list. Over ssh, container control
    /// commands (inspect, run, rm) go through
    /// [`control_argv`](Self::control_argv) with the same prelude but no login
    /// shell: a runtime in a prelude directory is found by both, one that only
    /// a login profile adds is found by the probe alone. The prelude is
    /// repeated inside the login shell because a profile may reset PATH, and
    /// because Kubernetes and provider control argv carry none.
    ///
    /// The probe prints [`PROBE_HIT`]/[`PROBE_MISS`] on stdout so a definite absent answer (`command -v` failed, exit still 0 via `||`) is
    /// distinguishable from ssh never reaching the remote (no sentinel) — see
    /// [`classify_probe`].
    ///
    /// `bin` is shell-quoted: it is a parameter of a public probe, and an
    /// unquoted name would run as script text on the remote host.
    fn probe_argv(&self, bin: &str) -> Vec<String> {
        let bin = util::sh_quote(bin);
        let probe = vec![
            "/bin/sh".to_string(),
            "-lc".to_string(),
            format!(
                "{REMOTE_PATH_PRELUDE}command -v {bin} >/dev/null 2>&1 && printf %s {PROBE_HIT} || printf %s {PROBE_MISS}"
            ),
        ];
        self.control_argv(&probe)
    }

    /// Three-state runtime presence probe (Local: PATH; remote: a login-shell
    /// probe through the placement's control primitive). Unlike
    /// [`has_binary`](Self::has_binary),
    /// this separates a genuinely-absent binary from an unreachable host so the
    /// caller never degrades a reachable remote to `Backend::None`. The probe is
    /// ssh-only even when the pane transport is mosh — mosh bootstraps over ssh,
    /// so ssh reachability is a valid precondition (and mosh can't capture
    /// non-interactive command output).
    ///
    /// Subprocess seam (cov_ignore); the decision logic lives in the pure,
    /// unit-tested `classify_probe`.
    pub fn probe_runtime(&self, bin: &str) -> RuntimeProbe {
        if matches!(self, Placement::AgentOnly { .. }) {
            return RuntimeProbe::Unreachable;
        }
        match self {
            Placement::Local => {
                if util::have(bin) {
                    RuntimeProbe::Present
                } else {
                    RuntimeProbe::Absent
                }
            }
            _ => {
                let argv = self.probe_argv(bin);
                // Bounded: a wedged control transport (ssh/provider exec that
                // connects then black-holes) must NOT block resolution forever.
                // On timeout/spawn-failure we get a typed error ⇒ `Unreachable`, which the
                // caller's retry + backend chain already handle. A clean exit maps
                // back through `classify_probe` (nonzero ⇒ transport failure ⇒
                // Unreachable; exit 0 ⇒ the stdout sentinel decides present/absent).
                match crate::sandbox::output_with_timeout(
                    &argv,
                    crate::sandbox::REMOTE_PROBE_TIMEOUT,
                ) {
                    Ok((success, stdout)) => {
                        classify_probe(Some(if success { 0 } else { 255 }), &stdout)
                    }
                    Err(_) => RuntimeProbe::Unreachable,
                }
            }
        }
    }

    /// Is the named binary present in this placement? (Local: PATH; remote: a
    /// login-shell probe through the placement's control primitive.) A remote
    /// `Unreachable` answer collapses to `false` here — callers that must not
    /// degrade on an unreachable host should use
    /// [`probe_runtime`](Self::probe_runtime) instead.
    pub fn has_binary(&self, bin: &str) -> bool {
        match self {
            Placement::Local => util::have(bin),
            _ => self.probe_runtime(bin) == RuntimeProbe::Present,
        }
    }

    /// Bring the placement's environment up: for `k8s`, apply/run the pod and
    /// wait for it to be `Ready`; for providers with a configured `up_command`,
    /// run that command. Other local/ssh/provider placements are no-ops here.
    /// Lifecycle commands have a bounded deadline and return errors for the
    /// caller to surface.
    pub fn ensure(&self) -> Result<(), String> {
        self.ensure_with_timeout(LIFECYCLE_TIMEOUT)
    }

    fn ensure_with_timeout(&self, timeout: std::time::Duration) -> Result<(), String> {
        match self {
            Placement::AgentOnly { .. } => Err(self.transport_refusal().map_or_else(
                || "agent-only placement has no process transport".to_string(),
                |refusal| refusal.to_string(),
            )),
            Placement::K8s(k) => {
                if k.pod_template.is_none()
                    && k.image.is_some()
                    && !K8sPlacement::valid_pod_name(k.pod_name())
                {
                    return Err(format!("invalid Kubernetes pod name `{}`", k.pod));
                }
                if let Some(argv) = k.ensure_argv() {
                    // `run` errors if the pod already exists — tolerate that, the
                    // subsequent wait confirms readiness either way.
                    if let Err(error) = run_argv_bounded(&argv, timeout)
                        && !is_already_exists(&error)
                    {
                        return Err(error);
                    }
                }
                run_argv_bounded(&k.wait_argv(), timeout)
            }
            Placement::Provider(p) if !p.up_command.is_empty() => {
                run_argv_bounded(&p.up_command, timeout)
            }
            _ => Ok(()),
        }
    }

    /// Tear the placement's environment down (k8s: delete the pod/manifest;
    /// provider: run its `down_command`).
    pub fn teardown(&self) -> Result<(), String> {
        self.teardown_with_timeout(LIFECYCLE_TIMEOUT)
    }

    fn teardown_with_timeout(&self, timeout: std::time::Duration) -> Result<(), String> {
        match self {
            Placement::AgentOnly { .. } => Err(self.transport_refusal().map_or_else(
                || "agent-only placement has no process transport".to_string(),
                |refusal| refusal.to_string(),
            )),
            Placement::K8s(k) => run_argv_bounded(&k.teardown_argv(), timeout),
            Placement::Provider(p) if !p.down_command.is_empty() => {
                run_argv_bounded(&p.down_command, timeout)
            }
            _ => Ok(()),
        }
    }

    /// The transport a private browser-preview forward can use, or the reason
    /// this placement has none. Only ssh/mosh targets have a point-to-point
    /// forward today; k8s, providers and agent-only environments are reported as
    /// unsupported rather than falling back to the host's loopback.
    pub fn preview_transport(&self) -> Result<&SshPlacement, String> {
        match self {
            Placement::Ssh(s) => Ok(s),
            other => Err(format!(
                "Private browser preview is unavailable for {} placement; open the app from a browser on that host",
                other.kind()
            )),
        }
    }

    /// argv that forwards a port from the environment to localhost, when the
    /// placement supports it (k8s `port-forward`). `None` otherwise.
    pub fn port_forward_argv(&self, spec: &str) -> Option<Vec<String>> {
        match self {
            Placement::K8s(k) => Some(k.port_forward_argv(spec)),
            _ => None,
        }
    }
}

/// Ceiling for one placement lifecycle command (`kubectl run`/`apply`/
/// `wait`/`delete`, a provider's `up_command`/`down_command`). Above the
/// `kubectl wait --timeout=120s` it bounds, so a slow-but-progressing pod
/// still reports its own readiness error; but finite, so an exec credential
/// plugin waiting on a prompt or a black-holed API server fails `ensure()`
/// instead of blocking pane-spawn resolution or `thegn env up` forever.
const LIFECYCLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Run an argv with an explicit deadline through the sandbox's bounded
/// runner: stdin is `/dev/null` (a command that wants to prompt reads EOF
/// rather than the host's terminal) and the process group is killed and
/// reaped at the deadline.
fn run_argv_bounded(argv: &[String], timeout: std::time::Duration) -> Result<(), String> {
    use crate::sandbox::proc;
    if argv.is_empty() {
        return Err("empty command".into());
    }
    let outcome = proc::run_bounded_detached(
        argv,
        timeout,
        proc::Capture {
            stdout: None,
            stderr: Some(64 * 1024),
        },
    );
    // The error reaches `thegn env up/down`, the sandbox-halt surface and
    // logs. A provider `up_command`/`down_command` can carry a credential
    // flag, and the command's stderr is remote-controlled text (an API
    // server's reply), so neither is echoed raw.
    let shown = lifecycle_command_display(argv);
    match outcome {
        proc::ProcOutcome::Timeout(_) => {
            Err(format!("`{shown}` timed out after {}s", timeout.as_secs()))
        }
        proc::ProcOutcome::Spawn(_) => Err(format!("`{shown}` could not run")),
        other => {
            let success = other.exit_success();
            match other.into_stderr() {
                Ok((true, _)) => Ok(()),
                Ok((false, stderr)) => Err(format!(
                    "`{shown}` failed: {}",
                    lifecycle_stderr_display(&stderr)
                )),
                Err(error)
                    if success == Some(true)
                        && matches!(
                            &error,
                            thegn_proc::ProcError::OutputLimit(thegn_proc::Which::Stderr)
                        ) =>
                {
                    // Stderr is diagnostic only: preserve a successful side effect when
                    // the bounded diagnostic capture alone filled. Pipe read and
                    // supervision failures remain visible to the caller.
                    Ok(())
                }
                Err(error) => Err(format!("`{shown}` failed: {error}")),
            }
        }
    }
}

/// A lifecycle argv as shown in an error: secret-bearing flag values and
/// known credential shapes are redacted and terminal controls made inert.
fn lifecycle_command_display(argv: &[String]) -> String {
    let joined = crate::ci_log::redact(&crate::log_redact::redact_argv(argv).join(" "));
    crate::terminal_text::display_text(&joined).into_owned()
}

/// A lifecycle command's captured stderr as shown in an error: known
/// credential shapes and separate flag/value pairs redacted, terminal controls
/// made inert.
fn lifecycle_stderr_display(stderr: &str) -> String {
    let redacted = crate::ci_log::redact(&crate::log_redact::redact_text(stderr.trim()));
    crate::ci_log::inert_controls(&redacted).into_owned()
}

fn is_already_exists(error: &str) -> bool {
    error.contains("already exists") || error.contains("AlreadyExists")
}

/// Re-export: the reconnect/retry policy moved to [`crate::retry`] when the
/// control plane learned to retry too (it was pane-specific here).
pub use crate::retry::ReconnectPolicy;

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_ssh_wrapper(command: &str) -> String {
        use base64::Engine as _;

        const PREFIX: &str = "/bin/sh -c 'if decoded=$(printf %s ";
        let payload = command
            .strip_prefix(PREFIX)
            .and_then(|body| {
                body.split_once(" | base64 -d 2>/dev/null)")
                    .map(|parts| parts.0)
            })
            .expect("fixed SSH wrapper");
        String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(payload)
                .expect("decode SSH script"),
        )
        .expect("SSH script is UTF-8")
    }

    // --- lifecycle runner (THE-3511) ------------------------------------------

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| (*p).to_string()).collect()
    }

    #[test]
    #[cfg(unix)]
    fn a_hung_lifecycle_command_times_out_with_an_error_naming_it() {
        // A provider `up_command` (or `kubectl run` whose API server
        // black-holes) used to block `ensure()` forever: no deadline at all.
        let started = std::time::Instant::now();
        let err = run_argv_bounded(
            &argv(&["sleep", "30"]),
            std::time::Duration::from_millis(300),
        )
        .expect_err("a hung lifecycle command must fail, not block");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the deadline was not enforced: {:?}",
            started.elapsed()
        );
        assert!(
            err.contains("`sleep 30`"),
            "error must name the command: {err}"
        );
        assert!(
            err.contains("timed out"),
            "error must say it timed out: {err}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_lifecycle_command_that_prompts_reads_eof_not_the_terminal() {
        // An exec credential plugin that prompts must see EOF on stdin (and
        // fail) rather than wait on the host's inherited terminal.
        let err = run_argv_bounded(
            &argv(&["sh", "-c", "read -r answer || exit 7; exit 0"]),
            std::time::Duration::from_secs(20),
        )
        .expect_err("stdin must be at EOF, so the prompt fails");
        assert!(
            err.contains("failed"),
            "expected a non-zero exit, got: {err}"
        );
        assert!(
            !err.contains("timed out"),
            "the prompt blocked on stdin: {err}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn lifecycle_failures_keep_their_stderr_and_success_is_ok() {
        assert_eq!(
            run_argv_bounded(&argv(&["true"]), LIFECYCLE_TIMEOUT),
            Ok(())
        );
        let err = run_argv_bounded(
            &argv(&["sh", "-c", "echo pod exists >&2; exit 1"]),
            LIFECYCLE_TIMEOUT,
        )
        .expect_err("non-zero exit is an error");
        assert!(err.contains("failed: pod exists"), "stderr lost: {err}");
        let err = run_argv_bounded(&argv(&["/nonexistent/thegn-up"]), LIFECYCLE_TIMEOUT)
            .expect_err("spawn failure is an error");
        assert!(err.contains("could not run"), "{err}");
        assert_eq!(
            run_argv_bounded(&[], LIFECYCLE_TIMEOUT),
            Err("empty command".to_string())
        );
    }

    #[test]
    #[cfg(unix)]
    fn lifecycle_errors_redact_credentials_and_neutralize_terminal_controls() {
        // A provider `up_command` may carry an API token flag, and a failing
        // command's stderr is remote-controlled text. Neither may reach the
        // `env up` / sandbox-halt error verbatim.
        let token = format!("ghp_{}", "a".repeat(36));
        let script = format!(
            "printf '%s\\033]52;c;cHduZWQ=\\007\\n' 'bad credential {token}' >&2; \
             printf '%s %s\\n' \"$0\" \"$1\" >&2; exit 1"
        );
        let err = run_argv_bounded(
            &argv(&["sh", "-c", &script, "--api-token", "flag-secret-value"]),
            LIFECYCLE_TIMEOUT,
        )
        .expect_err("non-zero exit is an error");
        assert!(err.contains("failed:"), "{err}");
        assert!(err.contains("bad credential"), "stderr lost: {err}");
        assert!(!err.contains(&token), "stderr token leaked: {err}");
        assert!(
            !err.contains("flag-secret-value"),
            "separate flag value leaked in argv or stderr: {err}"
        );
        assert!(!err.contains('\u{1b}'), "raw ESC reached the error: {err}");
        assert!(!err.contains('\u{7}'), "raw BEL reached the error: {err}");

        let err = run_argv_bounded(
            &argv(&[
                "sh",
                "-c",
                "sleep 30",
                "thegn-up",
                "--token=flag-secret-value",
            ]),
            std::time::Duration::from_millis(200),
        )
        .expect_err("timeout is an error");
        assert!(err.contains("timed out"), "{err}");
        assert!(
            !err.contains("flag-secret-value"),
            "argv token leaked on timeout: {err}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn ensure_propagates_a_timed_out_kubectl_apply_without_waiting() {
        let (dir, kubectl) =
            fake_kubectl("#!/bin/sh\necho apply-called > \"$0.called\"\nsleep 30\n");
        let placement = Placement::K8s(K8sPlacement {
            kubectl: kubectl.to_string_lossy().into_owned(),
            context: None,
            namespace: None,
            pod: "work".into(),
            container: None,
            pod_template: Some("manifest.yaml".into()),
            image: None,
        });
        let error = placement
            .ensure_with_timeout(std::time::Duration::from_millis(300))
            .expect_err("apply timeout must fail ensure");
        assert!(
            error.contains("apply -f manifest.yaml"),
            "wrong command: {error}"
        );
        assert!(error.contains("timed out"), "timeout was lost: {error}");
        let called = std::fs::read_to_string(dir.join("kubectl.called")).expect("apply ran");
        assert!(called.contains("apply"));
        assert!(
            !dir.join("kubectl.waited").exists(),
            "a timed-out apply must not fall through to kubectl wait"
        );
        std::fs::remove_dir_all(dir).expect("remove fake kubectl directory");
    }

    #[test]
    #[cfg(unix)]
    fn ensure_keeps_the_readiness_check_for_an_already_existing_pod() {
        let (dir, kubectl) = fake_kubectl(
            "#!/bin/sh\ncase \"$1\" in\n  apply) echo 'AlreadyExists: resource exists' >&2; exit 1 ;;\n  wait) echo wait > \"$0.waited\"; exit 0 ;;\nesac\n",
        );
        let placement = Placement::K8s(K8sPlacement {
            kubectl: kubectl.to_string_lossy().into_owned(),
            context: None,
            namespace: None,
            pod: "work".into(),
            container: None,
            pod_template: Some("manifest.yaml".into()),
            image: None,
        });
        assert_eq!(
            placement.ensure_with_timeout(std::time::Duration::from_secs(2)),
            Ok(())
        );
        assert!(
            dir.join("kubectl.waited").exists(),
            "readiness check was skipped"
        );
        std::fs::remove_dir_all(dir).expect("remove fake kubectl directory");
    }

    #[test]
    #[cfg(unix)]
    fn successful_lifecycle_command_with_oversized_stderr_stays_successful() {
        let err = run_argv_bounded(
            &argv(&[
                "/bin/sh",
                "-c",
                "i=0; while [ $i -lt 70000 ]; do printf x >&2; i=$((i + 1)); done",
            ]),
            std::time::Duration::from_secs(10),
        );
        assert_eq!(err, Ok(()));
    }

    #[test]
    #[cfg(unix)]
    fn a_successful_lifecycle_command_leaves_its_redirected_helper_running() {
        let root = std::env::temp_dir().join(format!(
            "thegn-placement-helper-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir(&root).expect("create helper test directory");
        let marker = root.join("survived");
        let command = format!(
            "(sleep 0.2; touch '{}') </dev/null >/dev/null 2>&1 & exit 0",
            marker.display()
        );
        assert_eq!(
            run_argv_bounded(
                &argv(&["/bin/sh", "-c", &command]),
                std::time::Duration::from_secs(5)
            ),
            Ok(())
        );
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(
            marker.exists(),
            "background helper was killed after leader exit"
        );
        std::fs::remove_dir_all(root).expect("remove helper test directory");
    }

    #[cfg(unix)]
    fn fake_kubectl(script: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!(
            "thegn-placement-kubectl-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir(&dir).expect("create fake kubectl directory");
        let kubectl = dir.join("kubectl");
        std::fs::write(&kubectl, script).expect("write fake kubectl");
        let mut permissions = std::fs::metadata(&kubectl)
            .expect("read fake kubectl metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&kubectl, permissions).expect("make fake kubectl executable");
        (dir, kubectl)
    }

    #[test]
    fn the_lifecycle_deadline_outlasts_the_kubectl_wait_it_bounds() {
        // `kubectl wait --timeout=120s` must report its own readiness error
        // before the outer deadline fires.
        assert!(LIFECYCLE_TIMEOUT > std::time::Duration::from_secs(120));
    }

    /// Regression pin (THE-2044): EVERY provider kind, with default config
    /// (no exec_command), either reaches its sandbox through a non-host
    /// prefix or is refused. No provider placement may yield an argv whose
    /// first element is `/bin/sh` (a host shell). Iterates `Kind::ALL`, so a
    /// new kind is covered automatically.
    #[test]
    fn every_provider_kind_has_a_transport_or_a_refusal() {
        use crate::config::{EnvConfig, EnvProviderConfig, EnvProviderKind, PlacementMode};
        use crate::seam::Kind;
        let sb = crate::config::SandboxConfig::default();
        let wt = std::path::Path::new("/home/u/code/repo/worktrees/repo/dev");
        let loc = crate::remote::GitLoc::Local(wt.to_path_buf());
        for kind in EnvProviderKind::ALL {
            let envc = EnvConfig {
                placement: PlacementMode::Provider,
                provider: EnvProviderConfig {
                    api_version: None,
                    provider: kind.as_str().into(),
                    ..Default::default()
                },
                ..Default::default()
            };
            let p = crate::envbuild::build_env_placement(
                "test",
                &envc,
                &sb,
                &loc,
                wt,
                std::path::Path::new("/home/u/code/repo"),
            );
            assert!(p.is_provider(), "{kind}: provider placement expected");
            if let Some(reason) = p.transport_refusal() {
                // Agent-only kinds (claude-cloud) refuse every pane transport.
                assert!(
                    matches!(reason, TransportRefusal::AgentOnly { .. })
                        || reason.to_string().contains("no remote exec transport"),
                    "{kind}: {reason}"
                );
                continue;
            }
            let argv = vec!["claude".to_string()];
            for wrapped in [p.interactive_argv(&argv), p.control_argv(&argv)] {
                assert_ne!(
                    wrapped.first().map(String::as_str),
                    Some("/bin/sh"),
                    "{kind}: provider argv must never be a bare host shell: {wrapped:?}"
                );
            }
        }
    }

    fn provider(interactive: &[&str], control: &[&str]) -> Placement {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        Placement::Provider(ProviderPlacement {
            provider: "daytona".into(),
            id: "dev".into(),
            interactive_prefix: v(interactive),
            control_prefix: v(control),
            up_command: Vec::new(),
            down_command: Vec::new(),
        })
    }

    #[test]
    fn transport_refusal_requires_both_prefixes() {
        assert!(
            provider(&["x", "--"], &["x", "--"])
                .transport_refusal()
                .is_none()
        );
        let r = provider(&[], &["x", "--"])
            .transport_refusal()
            .expect("empty interactive");
        assert!(r.to_string().contains("`daytona:dev`"), "{r}");
        assert!(provider(&["x", "--"], &[]).transport_refusal().is_some());
        assert!(provider(&[], &[]).transport_refusal().is_some());
        assert!(Placement::Local.transport_refusal().is_none());
        assert!(
            Placement::Ssh(SshPlacement::plain(
                "h".into(),
                22,
                false,
                TransportKind::Ssh
            ))
            .transport_refusal()
            .is_none()
        );
    }

    #[test]
    fn agent_only_transport_refusal_is_exact_and_starts_no_process() {
        let placement = Placement::AgentOnly {
            provider: "codex-cloud".into(),
            environment: "cloud-dev".into(),
        };
        let refusal = placement.transport_refusal().expect("agent-only refusal");
        assert_eq!(
            refusal.to_string(),
            "cloud-dev runs cloud workers only; use `thegn worker spawn --env cloud-dev`"
        );
        assert!(placement.interactive_argv(&["sh".into()]).is_empty());
        assert!(placement.control_argv(&["true".into()]).is_empty());
        assert_eq!(placement.probe_runtime("sh"), RuntimeProbe::Unreachable);
        assert!(placement.ensure().is_err());
        assert!(placement.teardown().is_err());
        assert!(placement.port_forward_argv("8080").is_none());
    }

    #[test]
    fn classify_probe_three_states() {
        // Definite answers require the remote shell to have emitted a sentinel.
        assert_eq!(
            classify_probe(Some(0), PROBE_HIT),
            RuntimeProbe::Present,
            "hit sentinel ⇒ present"
        );
        assert_eq!(
            classify_probe(Some(0), PROBE_MISS),
            RuntimeProbe::Absent,
            "miss sentinel (command -v failed, exit 0 via `||`) ⇒ absent"
        );
        // ssh transport failures / spawn errors are never "absent".
        assert_eq!(classify_probe(Some(255), ""), RuntimeProbe::Unreachable);
        assert_eq!(classify_probe(None, ""), RuntimeProbe::Unreachable);
        // Exit 0 but no sentinel ⇒ the remote never ran our probe (mangled login
        // profile / killed connection) — inconclusive, not absent.
        assert_eq!(classify_probe(Some(0), ""), RuntimeProbe::Unreachable);
        // Login-shell banner noise on stdout is tolerated (contains, not equals).
        assert_eq!(
            classify_probe(Some(0), &format!("motd banner\n{PROBE_HIT}")),
            RuntimeProbe::Present
        );
    }

    #[test]
    fn probe_argv_emits_sentinels_through_login_shell() {
        let p = SshPlacement::plain("dev@box".into(), 22, true, TransportKind::Ssh);
        let argv = Placement::Ssh(p).probe_argv("podman");
        let decoded = decode_ssh_wrapper(argv.last().unwrap());
        assert!(decoded.contains("-lc"), "probes via login shell: {decoded}");
        assert!(decoded.contains(PROBE_HIT) && decoded.contains(PROBE_MISS));
        assert!(decoded.contains("command -v podman"));
    }

    #[test]
    fn probe_argv_extends_path_before_lookup() {
        let placement = Placement::Ssh(SshPlacement::plain(
            "dev@box".into(),
            22,
            true,
            TransportKind::Ssh,
        ));
        let argv = placement.probe_argv("podman");
        let decoded = decode_ssh_wrapper(argv.last().unwrap());
        let prelude = decoded.find(REMOTE_PATH_PRELUDE).unwrap();
        let lookup = decoded.find("command -v podman").unwrap();
        assert!(
            prelude < lookup,
            "PATH prelude follows probe lookup: {decoded}"
        );
    }

    #[test]
    fn ssh_control_argv_extends_path_and_other_placements_do_not() {
        let argv: Vec<String> = ["podman", "inspect", "x"].map(String::from).into();
        for kind in [TransportKind::Ssh, TransportKind::Mosh] {
            let ssh = Placement::Ssh(SshPlacement::plain("dev@box".into(), 22, true, kind));
            let wrapped = ssh.control_argv(&argv);
            assert_eq!(
                decode_ssh_wrapper(wrapped.last().unwrap()),
                format!("{REMOTE_PATH_PRELUDE}podman inspect x")
            );
        }

        assert_eq!(
            provider(&["i"], &["c", "--"]).control_argv(&argv),
            ["c", "--", "/bin/sh", "-lc", "podman inspect x"]
        );
        let k8s = Placement::K8s(K8sPlacement {
            kubectl: "kubectl".into(),
            context: None,
            namespace: None,
            pod: "p".into(),
            container: None,
            pod_template: None,
            image: None,
        });
        assert!(
            k8s.control_argv(&argv)
                .ends_with(&["/bin/sh", "-lc", "podman inspect x"].map(String::from))
        );
    }

    #[test]
    fn remote_launch_script_extends_path_before_dtach_lookup() {
        for kind in [TransportKind::Ssh, TransportKind::Mosh] {
            let script = remote_launch_script(kind, "id", "echo hi");
            assert!(script.starts_with(REMOTE_PATH_PRELUDE));
            let path = script.find("/opt/homebrew/bin").unwrap();
            let lookup = script.find("command -v dtach").unwrap();
            assert!(path < lookup, "PATH prelude follows dtach lookup: {script}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn probe_argv_quotes_the_binary_name_so_it_cannot_run_as_script() {
        // `probe_runtime` is public; a name carrying shell syntax must be
        // looked up as one word, never executed on the placement.
        let argv = Placement::Local.probe_argv("thegn-no-such-bin || printf INJECTED; false");
        assert_eq!(argv[..2], ["/bin/sh".to_string(), "-lc".to_string()]);
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&argv[2])
            .output()
            .expect("run probe script");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stdout.contains("INJECTED"),
            "probe ran injected text: {stdout}"
        );
        assert_eq!(classify_probe(Some(0), &stdout), RuntimeProbe::Absent);
        // An ordinary name is unchanged.
        assert!(Placement::Local.probe_argv("podman")[2].contains("command -v podman "));
    }

    #[test]
    fn local_probe_runtime_is_present_absent_never_unreachable() {
        assert_eq!(Placement::Local.probe_runtime("sh"), RuntimeProbe::Present);
        assert_eq!(
            Placement::Local.probe_runtime("definitely-not-a-real-binary-zzz"),
            RuntimeProbe::Absent
        );
    }

    #[test]
    fn local_is_passthrough() {
        let p = Placement::Local;
        let argv = vec!["podman".to_string(), "exec".into(), "x".into()];
        assert_eq!(p.interactive_argv(&argv), argv);
        assert_eq!(p.control_argv(&argv), argv);
        assert!(p.is_local());
        assert_eq!(p.label(), "local");
    }

    #[test]
    fn is_provider_only_true_for_provider_placement() {
        let prov = Placement::Provider(ProviderPlacement {
            provider: "machine0".into(),
            id: "i".into(),
            interactive_prefix: vec!["a".into()],
            control_prefix: vec!["b".into()],
            up_command: Vec::new(),
            down_command: Vec::new(),
        });
        assert!(prov.is_provider());
        assert!(!Placement::Local.is_provider());
        assert!(
            !Placement::Ssh(SshPlacement::plain(
                "dev@box".into(),
                22,
                true,
                TransportKind::Ssh,
            ))
            .is_provider()
        );
    }

    #[test]
    fn ssh_plain_matches_legacy_shape() {
        let p = Placement::Ssh(SshPlacement::plain(
            "dev@box".into(),
            22,
            true,
            TransportKind::Ssh,
        ));
        let argv = vec!["podman".to_string(), "exec".into(), "c".into()];
        let out = p.interactive_argv(&argv);
        // ssh ... -A ... -t dev@box -- '/bin/sh -lc <quoted-script>'
        assert_eq!(out[0], "ssh");
        assert!(out.contains(&"-A".to_string()));
        assert!(out.contains(&"-t".to_string()));
        assert!(out.contains(&"dev@box".to_string()));
        // The remote command is one fixed wrapper; its script is base64 data.
        assert_eq!(out[out.len() - 2], "--");
        assert!(
            out.last()
                .unwrap()
                .starts_with("/bin/sh -c 'if decoded=$(printf %s ")
        );

        let raw = util::sh_join(&argv);
        let session_id = dtach_session_id(
            &SshPlacement::plain("dev@box".into(), 22, true, TransportKind::Ssh),
            &raw,
        );
        let remote_cmd = remote_launch_script(TransportKind::Ssh, &session_id, &raw);
        let expected = ssh_remote_command(&util::sh_join(&[
            "/bin/sh".to_string(),
            "-lc".to_string(),
            remote_cmd,
        ]));
        assert_eq!(out[out.len() - 1], expected);
        // Plain target adds no -F/-J/-i.
        assert!(!out.contains(&"-F".to_string()));
        assert!(!out.contains(&"-J".to_string()));
    }

    #[test]
    fn interactive_wrap_refuses_ssh_without_usable_dtach() {
        let p = Placement::Ssh(SshPlacement::plain(
            "dev@box".into(),
            22,
            true,
            TransportKind::Ssh,
        ));
        let argv = vec!["echo".to_string(), "hello".to_string()];
        let out = p.interactive_argv(&argv);
        let cmd = out.last().unwrap();

        // The command only runs inside dtach. The no-dtach branch warns and
        // exits, so detaching can never silently lose the remote shell.
        // Check the decoded script's refusal branch and that the SSH command
        // carries it through the fixed wrapper.
        let raw = util::sh_join(&argv);
        let ssh = SshPlacement::plain("dev@box".into(), 22, true, TransportKind::Ssh);
        let script = remote_launch_script(TransportKind::Ssh, &dtach_session_id(&ssh, &raw), &raw);
        assert!(script.contains("; else printf '%s\\n' 'thegn: refusing to start this ssh pane"));
        assert!(script.contains("; exit 125; fi"));
        assert_eq!(PANE_REFUSED_EXIT, 125);
        assert!(dtach_missing_warning().starts_with(PANE_REFUSED_PREFIX));
        assert!(!script.contains("else exec echo hello"));
        assert_eq!(
            *cmd,
            ssh_remote_command(&util::sh_join(&[
                "/bin/sh".to_string(),
                "-lc".to_string(),
                script,
            ]))
        );
    }

    #[test]
    fn ssh_without_dtach_warns_and_refuses_to_run_remote_command() {
        let raw = "printf 'remote command ran\\n'";
        let script = remote_launch_script(TransportKind::Ssh, "test-session", raw);
        // This test exercises the refusal branch; a host-installed dtach in
        // the shared PATH would launch a detached session instead.
        if [
            "/opt/homebrew/bin/dtach",
            "/usr/local/bin/dtach",
            "/run/current-system/sw/bin/dtach",
        ]
        .iter()
        .any(|path| std::path::Path::new(path).exists())
        {
            return;
        }
        let home = tempfile::tempdir().expect("create isolated remote home");
        let Some(shell) = crate::util::which_path("sh") else {
            return;
        };
        let output = std::process::Command::new(shell)
            .arg("-c")
            .arg(script)
            .env("PATH", "")
            .env("USER", "") // hides a dtach in the developer's per-user profile
            .envs(crate::testenv::state_env_all(home.path()))
            .current_dir(home.path())
            .output()
            .expect("run fake remote launch script");
        assert_eq!(output.status.code(), Some(125));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("no usable dtach"), "{stderr}");
        assert!(stderr.contains("install mosh-server"), "{stderr}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("remote command ran"));
    }

    #[cfg(unix)]
    #[test]
    fn mosh_ssh_fallback_warns_and_refuses_without_dtach() {
        let Some(shell) = crate::util::which_path("sh") else {
            return;
        };
        let Some(chmod) = crate::util::which_path("chmod") else {
            return;
        };
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let fake_bin = std::env::temp_dir().join(format!("thegn-mosh-fallback-{id}"));
        if std::fs::create_dir(&fake_bin).is_err() {
            return;
        }
        let Some(base64) = crate::util::which_path("base64") else {
            std::fs::remove_dir_all(&fake_bin).expect("remove fake SSH tools");
            return;
        };
        if std::os::unix::fs::symlink(base64, fake_bin.join("base64")).is_err() {
            std::fs::remove_dir_all(&fake_bin).expect("remove fake SSH tools");
            return;
        }
        let mosh = fake_bin.join("mosh");
        let ssh = fake_bin.join("ssh");
        let write_fake = |path: &std::path::Path, body: &str| {
            std::fs::write(path, body).and_then(|()| {
                std::process::Command::new(&chmod)
                    .arg("700")
                    .arg(path)
                    .status()
                    .and_then(|status| {
                        if status.success() {
                            Ok(())
                        } else {
                            Err(std::io::Error::other("chmod failed"))
                        }
                    })
            })
        };
        let mosh_script = concat!(
            "#!/bin/sh\n",
            "printf '%s\\n' 'mosh-server: command not found' >&2\n",
            "exit 1\n",
        );
        let ssh_script = format!(
            "#!/bin/sh\n\
             while [ \"$1\" != -- ] && [ $# -gt 0 ]; do shift; done\n\
             [ $# -gt 0 ] && shift\n\
             PATH={}\n\
             export PATH\n\
             remote_command=$1\n\
             exec /bin/sh -c \"$remote_command\"\n",
            util::sh_quote(&fake_bin.to_string_lossy())
        );
        if write_fake(&mosh, mosh_script).is_err() || write_fake(&ssh, &ssh_script).is_err() {
            std::fs::remove_dir_all(&fake_bin).expect("remove fake SSH tools");
            return;
        }

        let placement = SshPlacement::plain("example-host".into(), 22, false, TransportKind::Mosh);
        let argv = Placement::Ssh(placement)
            .interactive_argv(&["printf".into(), "remote backend ran".into()]);
        let output = std::process::Command::new(shell)
            .arg("-c")
            .arg(&argv[2])
            .args(&argv[3..])
            .env("PATH", format!("{}:/usr/bin:/bin", fake_bin.display()))
            .env("USER", "") // hides a dtach in the developer's per-user profile
            .output();
        std::fs::remove_dir_all(&fake_bin).expect("remove fake SSH tools");
        let output = output.expect("run fake mosh and SSH launch");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(125), "{stderr}");
        assert!(stderr.contains(MOSH_SERVER_MISSING_NOTICE), "{stderr}");
        assert!(stderr.contains("no usable dtach"), "{stderr}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("remote backend ran"));
    }

    #[test]
    fn warning_text_names_the_fix() {
        let w = dtach_missing_warning();
        assert!(w.contains("brew install dtach"));
        assert!(w.contains("apt install dtach"));
        assert!(w.contains("install mosh-server and use mosh transport"));
        assert!(w.contains("dtach is on the non-interactive SSH PATH"));
        assert!(!w.contains('\''), "must stay safe inside single quotes");
    }

    #[test]
    fn mosh_fallback_has_no_warning() {
        let s = remote_launch_script(TransportKind::Mosh, "id", "echo hi");
        assert!(s.contains("; else exec echo hi; fi"));
        assert!(!s.contains("no usable dtach"));
    }

    #[test]
    fn dtach_socket_is_host_computed_and_private() {
        let argv = vec![
            "podman".to_string(),
            "exec".into(),
            "-it".into(),
            "thegn-a".into(),
            "sh".into(),
        ];
        let placement = Placement::Ssh(SshPlacement::plain(
            "dev@box".into(),
            22,
            true,
            TransportKind::Mosh,
        ));
        let command = placement.interactive_argv(&argv);
        let remote = command.last().unwrap();
        let decoded = decode_ssh_wrapper(&format!("/bin/sh -c '{remote}'"));

        let ssh = SshPlacement::plain("dev@box".into(), 22, true, TransportKind::Mosh);
        let session_id = dtach_session_id(&ssh, &util::sh_join(&argv));
        assert_eq!(session_id, "c7502a83e59a8b5c8c0554f0972505b4");
        assert!(decoded.contains(&format!("$d/{session_id}")));
        assert!(decoded.contains("XDG_RUNTIME_DIR"));
        assert!(decoded.contains("[ ! -L \"$d\" ]") && decoded.contains("[ -O \"$d\" ]"));
        assert!(decoded.contains("chmod 700 \"$d\""));
        assert!(!decoded.contains("THEGN_WORKTREE"));
        assert!(!decoded.contains("md5sum"));
        assert!(!decoded.contains("/tmp/tg-socket"));
    }

    #[test]
    fn distinct_commands_get_distinct_dtach_sessions() {
        let command_a = util::sh_join(&[
            "podman".into(),
            "exec".into(),
            "-it".into(),
            "thegn-a".into(),
            "sh".into(),
        ]);
        let command_b = util::sh_join(&[
            "podman".into(),
            "exec".into(),
            "-it".into(),
            "thegn-b".into(),
            "sh".into(),
        ]);
        let ssh = SshPlacement::plain("dev@box".into(), 22, true, TransportKind::Ssh);
        let id = dtach_session_id(&ssh, &command_a);

        assert_ne!(id, dtach_session_id(&ssh, &command_b));
        let other_host = SshPlacement::plain("other@box".into(), 22, true, TransportKind::Ssh);
        assert_ne!(id, dtach_session_id(&other_host, &command_a));
        let other_port = SshPlacement::plain("dev@box".into(), 2222, true, TransportKind::Ssh);
        assert_ne!(id, dtach_session_id(&other_port, &command_a));
        let mut other_config = ssh.clone();
        other_config.ssh_config = Some("/tmp/thegn-ssh.conf".into());
        assert_ne!(id, dtach_session_id(&other_config, &command_a));
        let mut other_jump = ssh.clone();
        other_jump.jump_host = Some("bastion".into());
        assert_ne!(id, dtach_session_id(&other_jump, &command_a));
        let mut other_identity = ssh.clone();
        other_identity.identity = Some("/tmp/key".into());
        assert_ne!(id, dtach_session_id(&other_identity, &command_a));
        let mut other_args = ssh.clone();
        other_args.extra_args.push("-oProxyCommand=proxy".into());
        assert_ne!(id, dtach_session_id(&other_args, &command_a));
        assert_eq!(id, dtach_session_id(&ssh, &command_a));
    }

    #[test]
    fn hostile_worktree_strings_only_appear_sh_quoted() {
        let argv = vec![
            "podman".to_string(),
            "exec".into(),
            "a b*;$(x)\n".into(),
            "sh".into(),
        ];
        let raw = util::sh_join(&argv);
        let placement = Placement::Ssh(SshPlacement::plain(
            "dev@box".into(),
            22,
            true,
            TransportKind::Mosh,
        ));
        let command = placement.interactive_argv(&argv);
        let remote = command.last().unwrap();
        let decoded = decode_ssh_wrapper(&format!("/bin/sh -c '{remote}'"));
        let ssh = SshPlacement::plain("dev@box".into(), 22, true, TransportKind::Mosh);
        let session_id = dtach_session_id(&ssh, &raw);

        assert!(decoded.contains(&format!("$d/{session_id}")));
        assert!(
            session_id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        // The decoded body runs `/bin/sh -lc <script>`, so the launch script
        // is quoted once more inside it; check the script itself.
        let script = remote_launch_script(TransportKind::Mosh, &session_id, &raw);
        assert_eq!(
            decoded,
            util::sh_join(&["/bin/sh".to_string(), "-lc".to_string(), script.clone()])
        );
        assert_eq!(script.matches(&raw).count(), 2);
        assert!(raw.contains("'a b*;$(x)\n'"));
    }

    #[test]
    fn remote_binary_probe_uses_login_shell() {
        // The availability probe must run under a *login* shell (`sh -lc`) so it
        // sees the same PATH as the real remote exec — on Nix/WSL2 hosts podman
        // is only on the login PATH. A bare `ssh host -- command -v podman`
        // regresses this and strands the placement on Backend::None.
        let p = Placement::Ssh(SshPlacement::plain(
            "dev@box".into(),
            22,
            false,
            TransportKind::Ssh,
        ));
        let argv = p.probe_argv("podman");
        let decoded = decode_ssh_wrapper(argv.last().unwrap());
        assert!(
            decoded.contains("/bin/sh -lc"),
            "probe not login-shell: {decoded}"
        );
        assert!(
            decoded.contains("command -v podman"),
            "probe missing bin: {decoded}"
        );
    }

    #[test]
    fn ssh_mosh_wraps_with_ssh_subcommand() {
        let p = Placement::Ssh(SshPlacement::plain(
            "h".into(),
            2222,
            false,
            TransportKind::Mosh,
        ));
        let out = p.interactive_argv(&["echo".into(), "hi".into()]);
        // A local `sh -c` fallback wrapper carries the mosh argv as "$@".
        assert_eq!(out[0], "/bin/sh");
        assert_eq!(out[1], "-c");
        assert_eq!(out[3], "thegn-mosh");
        let mosh = &out[4..];
        assert_eq!(mosh[0], "mosh");
        assert!(mosh[1].starts_with("--ssh="));
        // Non-default port is carried into the inner ssh.
        assert!(mosh[1].contains("-p"));
        assert!(mosh[1].contains("2222"));
        assert_eq!(mosh[2], "h");
    }

    #[cfg(unix)]
    #[test]
    fn successful_mosh_receives_shell_executable_and_arguments_separately() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("create fake mosh directory");
        let log = temp.path().join("mosh-argv");
        let fake_mosh = temp.path().join("mosh");
        std::fs::write(
            &fake_mosh,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n",
                util::sh_quote(&log.to_string_lossy())
            ),
        )
        .expect("write fake mosh");
        let mut permissions = std::fs::metadata(&fake_mosh)
            .expect("read fake mosh metadata")
            .permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&fake_mosh, permissions).expect("make fake mosh executable");

        let placement = Placement::Ssh(SshPlacement::plain(
            "example-host".into(),
            2222,
            false,
            TransportKind::Mosh,
        ));
        let argv = placement.interactive_argv(&["echo".into(), "hello".into()]);
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&argv[2])
            .args(&argv[3..])
            .env("PATH", temp.path())
            .output()
            .expect("run successful mosh wrapper");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let received = std::fs::read_to_string(log).expect("read fake mosh argv");
        let arguments = received.lines().collect::<Vec<_>>();
        assert!(arguments[0].starts_with("--ssh=ssh "), "{received}");
        assert!(arguments[0].contains("-p 2222"), "{received}");
        assert_eq!(arguments[1], "example-host");
        assert_eq!(arguments[2], "--");
        assert_eq!(arguments[3], "/bin/sh");
        assert_eq!(arguments[4], "-c");
        assert!(arguments[5].starts_with("if decoded=$(printf %s "));
        assert!(!arguments[5].contains("/bin/sh -c"));
        let server_command = format!("/bin/sh -c '{}'", arguments[5]);
        let decoded = decode_ssh_wrapper(&server_command);
        assert!(decoded.contains("/bin/sh -lc"), "{decoded}");
        assert!(decoded.contains("echo hello"), "{decoded}");
    }

    #[test]
    fn mosh_wrapper_falls_back_to_the_ssh_pane_with_a_notice() {
        let s = SshPlacement::plain("h".into(), 22, false, TransportKind::Mosh);
        let out = Placement::Ssh(s.clone()).interactive_argv(&["echo".into(), "hi".into()]);
        let script = &out[2];
        let raw = util::sh_join(&["echo".into(), "hi".into()]);
        let ssh_remote =
            remote_launch_script(TransportKind::Ssh, &dtach_session_id(&s, &raw), &raw);
        // The fallback is the plain-ssh pane with SSH persistence refusal.
        let ssh = util::sh_join(&s.ssh_tty_argv(&ssh_remote));
        assert!(script.contains(&format!("exec {ssh}\n")), "{script}");
        assert!(ssh_remote.contains("exit 125"));
        assert!(!ssh_remote.contains("else exec echo hi"));
        assert!(ssh.contains(" -t h -- "), "{ssh}");
        // stderr is captured, replayed, and the notices are the shared constants.
        assert!(script.contains("\"$@\" 2>\"$f\""), "{script}");
        assert!(script.contains("cat \"$f\" >&2"), "{script}");
        assert!(script.contains(&util::sh_quote(MOSH_SERVER_MISSING_NOTICE)));
        assert!(script.contains(&util::sh_quote(MOSH_STARTUP_FAILED_NOTICE)));
        for m in MOSH_SERVER_MISSING_MARKERS
            .iter()
            .chain(MOSH_STARTUP_FAILED_MARKERS)
        {
            assert!(script.contains(&util::sh_quote(m)), "marker {m}: {script}");
        }
        // Any other failure keeps mosh's own exit status (no fallback).
        assert!(script.contains("else exit \"$rc\"; fi"), "{script}");
    }

    #[test]
    fn mosh_failure_classification_covers_shell_wordings() {
        for stderr in [
            "bash: mosh-server: command not found\n\
             /usr/bin/mosh: Did not find mosh server startup message.",
            "sh: 1: mosh-server: not found",
            "zsh:1: command not found: mosh-server",
            "BASH: MOSH-SERVER: COMMAND NOT FOUND",
        ] {
            assert_eq!(
                classify_mosh_failure(stderr),
                MoshFailure::ServerMissing,
                "{stderr}"
            );
        }
        assert_eq!(
            classify_mosh_failure(
                "ssh: connect to host h port 22: Connection refused\n\
                 /usr/bin/mosh: Did not find mosh server startup message."
            ),
            MoshFailure::StartupFailed
        );
        assert_eq!(
            classify_mosh_failure("mosh: Nothing received from server on UDP port 60001."),
            MoshFailure::Other
        );
        assert_eq!(classify_mosh_failure(""), MoshFailure::Other);
    }

    #[test]
    fn mosh_falls_back_only_when_no_session_started() {
        let missing = "bash: mosh-server: command not found";
        assert!(mosh_falls_back_to_ssh(false, missing));
        assert!(mosh_falls_back_to_ssh(
            false,
            "Did not find mosh server startup message"
        ));
        // A clean exit never falls back, even with a stale marker in stderr.
        assert!(!mosh_falls_back_to_ssh(true, missing));
        // A session that ended badly exits with mosh's status instead.
        assert!(!mosh_falls_back_to_ssh(
            false,
            "mosh-client: connection lost"
        ));
    }

    #[test]
    fn mosh_fallback_notice_names_the_fix() {
        let missing = mosh_fallback_notice(MoshFailure::ServerMissing).unwrap();
        assert!(missing.starts_with(MOSH_NOTICE_PREFIX));
        assert!(missing.contains("install mosh"), "{missing}");
        assert!(missing.contains("transport = \"ssh\""), "{missing}");
        assert!(missing.ends_with("Continuing over ssh."), "{missing}");
        assert!(!missing.contains('\n'), "one line: {missing}");
        let startup = mosh_fallback_notice(MoshFailure::StartupFailed).unwrap();
        assert!(startup.starts_with(MOSH_NOTICE_PREFIX));
        assert!(startup.contains("continuing over ssh"), "{startup}");
        assert_eq!(mosh_fallback_notice(MoshFailure::Other), None);
    }

    #[test]
    fn ssh_knobs_appended_only_when_set() {
        let mut s = SshPlacement::plain("h".into(), 22, false, TransportKind::Ssh);
        s.ssh_config = Some("/cfg".into());
        s.jump_host = Some("bastion".into());
        s.identity = Some("/id".into());
        s.extra_args = vec!["-o".into(), "StrictHostKeyChecking=no".into()];
        let base = s.ssh_base(true);
        assert!(base.windows(2).any(|w| w == ["-o", "ControlPath=none"]));
        assert!(base.windows(2).any(|w| w == ["-F", "/cfg"]));
        assert!(base.windows(2).any(|w| w == ["-J", "bastion"]));
        assert!(base.windows(2).any(|w| w == ["-i", "/id"]));
        assert!(
            base.windows(2)
                .any(|w| w == ["-o", "StrictHostKeyChecking=no"])
        );
    }

    #[test]
    fn a_jump_host_forces_the_pane_onto_ssh() {
        let mut s = SshPlacement::plain("u@build-host-1".into(), 22, false, TransportKind::Mosh);
        assert_eq!(s.pane_transport(), TransportKind::Mosh);
        assert_eq!(s.pane_transport_note(), None);
        assert!(s.interactive_wrap(&["zsh".into()]).contains(&"mosh".into()));

        s.jump_host = Some("bastion".into());
        assert_eq!(s.pane_transport_note(), Some(JUMP_HOST_SSH_NOTE));
        let argv = s.interactive_wrap(&["zsh".into()]);
        assert_eq!(argv[0], "ssh");
        assert!(argv.windows(2).any(|w| w == ["-J", "bastion"]), "{argv:?}");
        assert!(
            argv.windows(3).any(|w| w == ["-t", "u@build-host-1", "--"]),
            "{argv:?}"
        );
        assert!(!argv.iter().any(|a| a.contains("mosh")), "{argv:?}");

        // Exactly the pane an explicit ssh transport builds, including the
        // launch script that needs dtach.
        let mut explicit = s.clone();
        explicit.kind = TransportKind::Ssh;
        assert_eq!(argv, explicit.interactive_wrap(&["zsh".into()]));
        assert_eq!(explicit.pane_transport_note(), None);

        // Mosh is no remedy for a missing dtach behind a jump host.
        let script = s.launch_script(TransportKind::Ssh, "id", "zsh");
        assert!(script.contains(PANE_REFUSED_PREFIX), "{script}");
        assert!(script.contains("apt install dtach"), "{script}");
        assert!(!script.contains("mosh"), "{script}");

        let placement = Placement::Ssh(s);
        assert_eq!(placement.kind(), "ssh");
        assert_eq!(placement.label(), "ssh:u@build-host-1");
    }

    #[test]
    fn placement_and_target_share_a_mux_key() {
        let mut s = SshPlacement::plain("u@h".into(), 2222, false, TransportKind::Ssh);
        s.ssh_config = Some("/cfg".into());
        s.jump_host = Some("bastion".into());
        s.identity = Some("/id".into());
        s.extra_args = vec!["-o".into(), "User=x".into()];
        let target = crate::remote::SshTarget {
            host: s.host.clone(),
            port: s.port,
            forward_agent: true,
            ssh_config: s.ssh_config.clone(),
            jump_host: s.jump_host.clone(),
            identity: s.identity.clone(),
            extra_args: s.extra_args.clone(),
        };
        assert_eq!(s.mux_key(), target.mux_key());
    }

    #[test]
    fn a_user_control_socket_is_left_to_the_user() {
        use crate::remote::{SshTarget, control_path};
        for words in [&["-S", "/me/sock"][..], &["-qS/me/sock"]] {
            let extra: Vec<String> = words.iter().map(|w| w.to_string()).collect();
            let mut placement = SshPlacement::plain("u@h".into(), 22, false, TransportKind::Ssh);
            placement.extra_args = extra.clone();
            let target = SshTarget {
                extra_args: extra,
                ..SshTarget::plain("u@h".into(), 22, false)
            };
            assert_eq!(control_path(&placement.mux_key()), None);
            assert_eq!(control_path(&target.mux_key()), None);
            // Win32-OpenSSH has no sharing to manage either way.
            if crate::sandbox_backend::host_os() == crate::sandbox_backend::HostOs::Windows {
                continue;
            }
            for argv in [placement.ssh_base(true), target.ssh_base(true)] {
                assert!(
                    !argv
                        .iter()
                        .any(|a| a.starts_with("ControlMaster=") || a.starts_with("ControlPath=")),
                    "{argv:?}"
                );
            }
        }
    }

    #[test]
    fn ssh_placement_base_uses_host_mux() {
        use crate::remote::{ControlMux, MuxOffReason, mux_args};
        let s = SshPlacement::plain("u@h".into(), 22, false, TransportKind::Ssh);
        let joined = s.ssh_base(true).join(" ");
        // The placement goes through the host-aware decision, never `NoHost`.
        let expected = control_mux(&s.mux_key());
        assert_ne!(expected, ControlMux::Off(MuxOffReason::NoHost));
        for arg in mux_args(&expected, 0)
            .iter()
            .filter(|arg| arg.starts_with("Control") && !arg.starts_with("ControlPersist"))
        {
            assert!(joined.contains(arg.as_str()), "{arg} in {joined}");
        }
    }

    #[test]
    fn k8s_exec_argv() {
        let p = Placement::K8s(K8sPlacement {
            kubectl: "kubectl".into(),
            context: Some("company-prod".into()),
            namespace: Some("dev-blake".into()),
            pod: "tg-pod".into(),
            container: Some("dev".into()),
            pod_template: None,
            image: None,
        });
        let out = p.interactive_argv(&["echo".into(), "x".into()]);
        assert_eq!(out[0], "kubectl");
        assert!(out.windows(2).any(|w| w == ["--context", "company-prod"]));
        assert!(out.windows(2).any(|w| w == ["--namespace", "dev-blake"]));
        assert!(out.contains(&"exec".to_string()));
        assert!(out.contains(&"-it".to_string()));
        assert!(out.windows(2).any(|w| w == ["-c", "dev"]));
        assert_eq!(out[out.len() - 3], "/bin/sh");
        // control uses -i (no tty)
        let ctl = p.control_argv(&["true".into()]);
        assert!(ctl.contains(&"-i".to_string()));
        assert!(!ctl.contains(&"-it".to_string()));
    }

    #[test]
    fn control_argv_and_labels_across_variants() {
        // Local control is a passthrough and reports a missing binary as absent.
        let local = Placement::Local;
        assert_eq!(
            local.control_argv(&["true".into()]),
            vec!["true".to_string()]
        );
        assert!(!local.has_binary("definitely-not-a-real-binary-zzz"));

        // SSH control wraps with a batch ssh; label reflects the transport.
        let ssh = Placement::Ssh(SshPlacement::plain(
            "h".into(),
            22,
            false,
            TransportKind::Ssh,
        ));
        let ctl = ssh.control_argv(&["echo".into(), "x".into()]);
        assert_eq!(ctl[0], "ssh");
        assert_eq!(ctl[ctl.len() - 2], "--");
        assert_eq!(ssh.label(), "ssh:h");
        assert_eq!(
            Placement::Ssh(SshPlacement::plain(
                "h".into(),
                22,
                false,
                TransportKind::Mosh
            ))
            .label(),
            "mosh:h"
        );

        // K8s label without a namespace omits the `ns/` prefix.
        let k8s = Placement::K8s(K8sPlacement {
            kubectl: "kubectl".into(),
            context: None,
            namespace: None,
            pod: "p".into(),
            container: None,
            pod_template: None,
            image: None,
        });
        assert_eq!(k8s.label(), "k8s:p");

        // Provider control uses the control prefix.
        let prov = Placement::Provider(ProviderPlacement {
            provider: "daytona".into(),
            id: "i".into(),
            interactive_prefix: vec!["a".into()],
            control_prefix: vec!["b".into()],
            up_command: Vec::new(),
            down_command: Vec::new(),
        });
        assert_eq!(prov.control_argv(&["x".into()])[0], "b");
        // No up/down command ⇒ ensure/teardown are no-ops.
        assert!(prov.ensure().is_ok());
        assert!(prov.teardown().is_ok());
    }

    #[test]
    fn ssh_tcp_forward_uses_remote_loopback_and_other_placements_are_typed_unsupported() {
        let ssh = Placement::Ssh(SshPlacement::plain(
            "build-host-1".into(),
            22,
            false,
            TransportKind::Ssh,
        ));
        let argv = ssh.tcp_forward_argv(5173).expect("SSH has a TCP adapter");
        assert_eq!(argv[0], "ssh");
        assert!(argv.windows(2).any(|pair| pair == ["-W", "127.0.0.1:5173"]));
        assert_eq!(argv.last().map(String::as_str), Some("build-host-1"));

        let refusal = Placement::Local
            .tcp_forward_argv(5173)
            .expect_err("local loopback needs no remote adapter");
        assert_eq!(refusal.placement, "local");
        assert!(refusal.to_string().contains("does not support"));
    }

    #[test]
    fn control_stdin_forwarding_is_explicit_by_placement() {
        let k8s = Placement::K8s(K8sPlacement {
            kubectl: "kubectl".into(),
            context: None,
            namespace: None,
            pod: "p".into(),
            container: None,
            pod_template: None,
            image: None,
        });
        let provider = Placement::Provider(ProviderPlacement {
            provider: "daytona".into(),
            id: "i".into(),
            interactive_prefix: vec!["daytona".into()],
            control_prefix: vec!["daytona".into()],
            up_command: Vec::new(),
            down_command: Vec::new(),
        });
        assert!(
            Placement::Ssh(SshPlacement::plain(
                "h".into(),
                22,
                false,
                TransportKind::Ssh,
            ))
            .control_forwards_stdin()
        );
        assert!(k8s.control_forwards_stdin());
        assert!(!Placement::Local.control_forwards_stdin());
        assert!(!provider.control_forwards_stdin());
    }

    #[test]
    fn kind_is_the_transport_family_only() {
        assert_eq!(Placement::Local.kind(), "local");
        assert_eq!(
            Placement::Ssh(SshPlacement::plain(
                "dev@box".into(),
                22,
                false,
                TransportKind::Ssh
            ))
            .kind(),
            "ssh"
        );
        assert_eq!(
            Placement::Ssh(SshPlacement::plain(
                "dev@box".into(),
                22,
                false,
                TransportKind::Mosh
            ))
            .kind(),
            "mosh"
        );
        assert_eq!(
            Placement::K8s(K8sPlacement {
                kubectl: "kubectl".into(),
                context: None,
                namespace: Some("ns".into()),
                pod: "p".into(),
                container: None,
                pod_template: None,
                image: None,
            })
            .kind(),
            "k8s"
        );
        // Provider kind is the provider id (no sandbox id), unlike `label`.
        let prov = Placement::Provider(ProviderPlacement {
            provider: "sprite".into(),
            id: "abc123".into(),
            interactive_prefix: vec!["a".into()],
            control_prefix: vec!["b".into()],
            up_command: Vec::new(),
            down_command: Vec::new(),
        });
        assert_eq!(prov.kind(), "sprite");
        assert_eq!(prov.label(), "sprite:abc123");
    }

    #[test]
    fn k8s_lifecycle_argv() {
        // Template-driven: apply/delete the manifest; wait + port-forward target the pod.
        let tmpl = K8sPlacement {
            kubectl: "kubectl".into(),
            context: Some("ctx".into()),
            namespace: Some("ns".into()),
            pod: "tg".into(),
            container: None,
            pod_template: Some("/tmp/pod.yaml".into()),
            image: None,
        };
        let ensure = tmpl.ensure_argv().unwrap();
        assert!(ensure.windows(2).any(|w| w == ["apply", "-f"]));
        assert!(ensure.contains(&"/tmp/pod.yaml".to_string()));
        assert!(tmpl.wait_argv().contains(&"pod/tg".to_string()));
        assert!(
            tmpl.teardown_argv()
                .windows(2)
                .any(|w| w == ["-f", "/tmp/pod.yaml"])
        );
        assert!(
            tmpl.teardown_argv()
                .contains(&"--ignore-not-found".to_string())
        );
        let pf = tmpl.port_forward_argv("8080:80");
        assert!(pf.contains(&"port-forward".to_string()));
        assert!(pf.contains(&"8080:80".to_string()));

        // Image-driven: `kubectl run` spawns; delete targets the named pod.
        let img = K8sPlacement {
            kubectl: "kubectl".into(),
            context: None,
            namespace: None,
            pod: "tg".into(),
            container: None,
            pod_template: None,
            image: Some("debian:stable".into()),
        };
        let ensure = img.ensure_argv().unwrap();
        assert_eq!(ensure[1], "run");
        assert!(ensure.contains(&"--image=debian:stable".to_string()));
        assert!(img.teardown_argv().windows(2).any(|w| w == ["pod", "tg"]));

        // No template/image ⇒ pod assumed pre-existing (nothing to ensure).
        let bare = K8sPlacement {
            kubectl: "kubectl".into(),
            context: None,
            namespace: None,
            pod: "tg".into(),
            container: None,
            pod_template: None,
            image: None,
        };
        assert!(bare.ensure_argv().is_none());

        // ensure()/teardown() are no-ops (Ok) for non-k8s placements.
        assert!(Placement::Local.ensure().is_ok());
        assert!(Placement::Local.teardown().is_ok());
        assert!(Placement::Local.port_forward_argv("80").is_none());
    }

    #[test]
    fn k8s_lifecycle_argv_accepts_a_pod_resource_form() {
        // `[env.k8s] pod` may be written as `pod/tg` or `pods/tg`; exec,
        // lifecycle and forwarding must all target the same pod name.
        for spelling in ["pod/tg", "pods/tg"] {
            let k = K8sPlacement {
                kubectl: "kubectl".into(),
                context: None,
                namespace: None,
                pod: spelling.into(),
                container: None,
                pod_template: None,
                image: Some("debian:stable".into()),
            };
            let ensure = k.ensure_argv().expect("image spawns a pod");
            assert!(
                ensure.windows(2).any(|w| w == ["run", "tg"]),
                "{spelling}: {ensure:?}"
            );
            assert!(
                k.wait_argv().contains(&"pod/tg".to_string()),
                "{spelling}: {:?}",
                k.wait_argv()
            );
            assert!(
                k.teardown_argv().contains(&"pod/tg".to_string()),
                "{spelling}: {:?}",
                k.teardown_argv()
            );
            assert!(
                !k.teardown_argv().windows(2).any(|w| w == ["pod", "tg"]),
                "{spelling}: {:?}",
                k.teardown_argv()
            );
            assert!(
                k.port_forward_argv("8080").contains(&"pod/tg".to_string()),
                "{spelling}: {:?}",
                k.port_forward_argv("8080")
            );
        }
        // A bare valid name keeps the historical split `delete pod tg` argv.
        let bare = K8sPlacement {
            kubectl: "kubectl".into(),
            context: None,
            namespace: None,
            pod: "tg".into(),
            container: None,
            pod_template: None,
            image: None,
        };
        assert!(bare.teardown_argv().windows(2).any(|w| w == ["pod", "tg"]));
    }

    #[test]
    fn k8s_flag_like_pod_names_cannot_inject_lifecycle_options() {
        for spelling in ["pod/--all", "pods/--all"] {
            let k = K8sPlacement {
                kubectl: "kubectl".into(),
                context: None,
                namespace: None,
                pod: spelling.into(),
                container: None,
                pod_template: None,
                image: Some("debian:stable".into()),
            };
            // `kubectl run` takes a bare NAME, so an invalid name is refused
            // before any argv is built.
            assert!(k.ensure_argv().is_none(), "{spelling}");
            assert!(Placement::K8s(k.clone()).ensure().is_err(), "{spelling}");

            let delete = k.teardown_argv();
            assert!(
                delete.contains(&"pod/--all".to_string()),
                "{spelling}: {delete:?}"
            );
            assert!(
                !delete.iter().any(|arg| arg == "--all"),
                "{spelling} injected a flag: {delete:?}"
            );
            assert!(
                !delete.windows(2).any(|w| w == ["pod", "--all"]),
                "{spelling}: {delete:?}"
            );

            assert!(
                k.wait_argv().contains(&"pod/--all".to_string()),
                "{spelling}: {:?}",
                k.wait_argv()
            );
            assert!(
                k.port_forward_argv("8080")
                    .contains(&"pod/--all".to_string()),
                "{spelling}: {:?}",
                k.port_forward_argv("8080")
            );
        }
    }

    #[test]
    fn sshfs_mount_and_unmount_argv() {
        let mut s = SshPlacement::plain("u@box".into(), 2222, true, TransportKind::Ssh);
        s.identity = Some("/id".into());
        let m = s.sshfs_mount_argv("/srv/wt", "/local/mnt");
        assert_eq!(m[0], "sshfs");
        assert_eq!(m[1], "u@box:/srv/wt");
        assert_eq!(m[2], "/local/mnt");
        assert!(m.windows(2).any(|w| w == ["-p", "2222"]));
        assert!(m.windows(2).any(|w| w == ["-o", "reconnect"]));
        assert!(m.iter().any(|a| a == "IdentityFile=/id"));
        let u = SshPlacement::sshfs_unmount_argv("/local/mnt");
        assert_eq!(u, vec!["fusermount3", "-u", "/local/mnt"]);
    }

    #[test]
    fn provider_wraps_with_prefix() {
        let p = Placement::Provider(ProviderPlacement {
            provider: "daytona".into(),
            id: "abc123".into(),
            interactive_prefix: vec!["daytona".into(), "ssh".into(), "abc123".into(), "--".into()],
            control_prefix: vec!["daytona".into(), "ssh".into(), "abc123".into(), "--".into()],
            up_command: Vec::new(),
            down_command: Vec::new(),
        });
        let out = p.interactive_argv(&["ls".into()]);
        assert_eq!(&out[..4], &["daytona", "ssh", "abc123", "--"]);
        assert_eq!(out[4], "/bin/sh");
        assert_eq!(p.label(), "daytona:abc123");
    }
    #[test]
    fn ssh_preview_forward_is_loopback_only_point_to_point() {
        let mut ssh = SshPlacement::plain("build-host-1".into(), 2222, true, TransportKind::Ssh);
        ssh.jump_host = Some("bastion".into());
        let argv = ssh.preview_forward_argv(5173, 5173);
        let joined = argv.join(" ");
        assert!(
            joined.contains("-L 127.0.0.1:5173:127.0.0.1:5173"),
            "{joined}"
        );
        assert!(argv.contains(&"-N".to_string()));
        assert!(
            !argv.contains(&"-A".to_string()),
            "agent must not be forwarded"
        );
        assert!(joined.contains("ExitOnForwardFailure=yes"));
        assert!(joined.contains("BatchMode=yes"));
        assert!(!joined.contains("ClearAllForwardings=yes"));
        assert!(joined.contains("ForkAfterAuthentication=no"));
        assert!(joined.contains("ControlPath=none"));
        assert!(joined.contains("ForwardAgent=no"));
        assert!(joined.contains("-J bastion"));
        assert!(
            !joined.contains("ControlMaster=auto"),
            "own process, no shared master"
        );
        assert_eq!(argv.last().unwrap(), "build-host-1");
    }

    #[test]
    fn preview_generation_changes_when_the_target_is_repointed() {
        let a = SshPlacement::plain("build-host-1".into(), 22, false, TransportKind::Ssh);
        let mut b = a.clone();
        assert_eq!(a.generation_key(), b.generation_key());
        b.host = "build-host-2".into();
        assert_ne!(a.generation_key(), b.generation_key());
    }

    #[test]
    fn preview_generation_includes_advanced_routing_arguments() {
        let a = SshPlacement::plain("build-host-1".into(), 22, false, TransportKind::Ssh);
        let mut b = a.clone();
        b.extra_args.push("-oProxyCommand=ssh proxy".into());
        assert_ne!(a.generation_key(), b.generation_key());
    }

    #[test]
    fn preview_forward_ignores_raw_forwarding_and_backgrounding_arguments() {
        let mut ssh = SshPlacement::plain("build-host-1".into(), 22, false, TransportKind::Ssh);
        ssh.extra_args = vec![
            "-L0.0.0.0:8080:private:80".into(),
            "-R0.0.0.0:9090:localhost:90".into(),
            "-D1080".into(),
            "-f".into(),
            "-oForkAfterAuthentication=yes".into(),
        ];
        let argv = ssh.preview_forward_argv(5173, 5173);
        let joined = argv.join(" ");
        assert!(!joined.contains("ClearAllForwardings=yes"));
        assert!(joined.contains("ForkAfterAuthentication=no"));
        assert!(!joined.contains("0.0.0.0"));
        assert!(!argv.contains(&"-f".to_string()));
        assert!(!joined.contains("1080"));
    }

    #[test]
    fn ssh_preview_forward_is_present_in_effective_openssh_config() {
        let ssh = SshPlacement::plain("build-host-1".into(), 2222, false, TransportKind::Ssh);
        let argv = ssh.preview_forward_argv(5173, 5174);
        let host = argv.last().unwrap();
        let output = match std::process::Command::new(&argv[0])
            .args(&argv[1..argv.len() - 1])
            .args(["-G", "-F", "none"])
            .arg(host)
            .output()
        {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // OpenSSH is a test prerequisite; skip the ssh -G regression without it.
                return;
            }
            Err(error) => panic!("failed to run ssh -G: {error}"),
        };

        assert!(
            output.status.success(),
            "ssh -G failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let effective_config = String::from_utf8_lossy(&output.stdout);
        assert!(
            effective_config.lines().any(|line| {
                line.starts_with("localforward ")
                    && line.contains("[127.0.0.1]:5173")
                    && line.contains("[127.0.0.1]:5174")
            }),
            "expected the point-to-point preview forward in effective SSH config:\n{effective_config}"
        );
    }

    #[test]
    fn only_ssh_placements_have_a_preview_transport() {
        let ssh = Placement::Ssh(SshPlacement::plain(
            "build-host-1".into(),
            22,
            false,
            TransportKind::Ssh,
        ));
        assert!(ssh.preview_transport().is_ok());
        assert!(Placement::Local.preview_transport().is_err());
        let err = Placement::AgentOnly {
            provider: "sprite".into(),
            environment: "e".into(),
        }
        .preview_transport()
        .unwrap_err();
        assert!(err.contains("sprite placement"), "{err}");
    }
}
