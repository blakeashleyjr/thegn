//! Launching a Lead tab (THE-2171, THE-2187): the sandboxed agent argv.
//!
//! The Lead runs its agent CLI under bwrap on Linux or Seatbelt on macOS, with
//! the whole host readable, writes limited to the notes dir and harness home,
//! and every
//! control-socket location (the daemon socket dir, the state run dir, each
//! control-socket candidate, `$XDG_RUNTIME_DIR`) masked: the daemon's unix
//! socket grants implicit admin to any same-uid peer, so it must be
//! unreachable from the Lead's shell. The Lead reaches thegn only through its
//! scoped loopback token (`lead::mcp`) and localhost-only daemon listener
//! (forwarded by the Linux bridge and reached directly on macOS).
//!
//! b155: thegn's state/data/cache dirs and every harness home are masked as
//! well (THE-2221; only the notes dir, the private harness home and the MCP
//! files are re-exposed), and with `[lead] network = "isolated"` (the
//! default) Linux bwrap gives the Lead a private network namespace (THE-2220);
//! macOS Seatbelt limits it to the host proxy and control listener ports.
//!
//! The sandbox fails closed: no platform sandbox means no Lead, never a host
//! shell. This runs off the event loop, inside `handlers::materialize`.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use thegn_core::config::Config;
use thegn_core::config_lead::LeadNetwork;
use thegn_core::lead_sandbox::{self, HOST_SOCKETS, LeadMountPlan, UNSET_ENV};

/// Linux's unavailable-bwrap refusal used in injected tests.
#[cfg(test)]
const NO_BWRAP: &str = "the Lead needs bwrap (Linux); not available here";
/// Shared-host networking defeats the Lead's loopback and abstract-socket
/// boundary, so legacy configs are diagnosed but never admitted.
const HOST_NETWORK_REFUSED: &str = concat!(
    "[lead] network = \"host\" is refused because it exposes host loopback services and ",
    "abstract unix sockets; use \"isolated\""
);

/// The impure inputs of a Lead launch, injected so tests stay hermetic and can
/// force the fail-closed branches.
struct LeadHost<'a> {
    /// The supported local sandbox selected by this host.
    sandbox_backend: &'a dyn Fn() -> anyhow::Result<SandboxBackend>,
    /// Every registered repo root and local worktree path.
    repo_roots: &'a dyn Fn() -> anyhow::Result<Vec<PathBuf>>,
    /// The control-socket directories to hide behind a tmpfs.
    control_dirs: &'a dyn Fn(&Config) -> Vec<PathBuf>,
    /// The MCP plan for this tab (`lead::mcp::prepare`).
    mcp: &'a dyn Fn(&Config, &Path, &str) -> anyhow::Result<crate::lead::mcp::LeadMcpPlan>,
    /// Revoke a token if preflight fails after the MCP plan was minted.
    revoke_mcp: &'a dyn Fn(&Config, &str),
    /// Whether this pane is daemon-owned (drops `--die-with-parent`).
    daemon_owned: bool,
    /// `$XDG_STATE_HOME`: the parent of the Lead's private harness home.
    state_home: PathBuf,
    /// `$XDG_DATA_HOME` and `$XDG_CACHE_HOME`: their `thegn` dirs are masked.
    data_home: PathBuf,
    cache_home: PathBuf,
    /// `$HOME` (credentials and harness homes are masked beneath it).
    home: Option<PathBuf>,
    /// The account (passwd) home: a `file:~/...` secret ref resolves there
    /// first (`secret::file_ref_candidates`), so it is masked there too.
    account_home: Option<PathBuf>,
    /// thegn's own home (`util::thegn_dir()`): masked, with registered repos
    /// beneath it re-exposed read-only.
    thegn_dir: PathBuf,
    /// The config file (`Config::path()`): its dir is masked and only the
    /// file itself is re-exposed read-only.
    config_path: PathBuf,
    /// Resolve the agent command's program on the host, relative to its launch cwd.
    agent_program: &'a dyn Fn(&str, &Path) -> Option<PathBuf>,
    /// The thegn executable (`thegn mcp serve` runs it inside the Lead).
    current_exe: &'a dyn Fn() -> Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SandboxBackend {
    Bwrap,
    Seatbelt,
}

/// What a Lead launch is for: a tab's interactive TUI, or one bounded
/// headless turn (`lead.wake` with no tab open). Both share every mount,
/// mask and the fail-closed platform sandbox; only the command, caller id and the
/// process wrapper differ.
pub(crate) enum LeadMode<'a> {
    Interactive {
        group: &'a str,
        tab: usize,
    },
    /// `caller` is this turn's own caller id and token label
    /// (`lead::mcp::wake_caller`); the wake path revokes it once the turn ends.
    Headless {
        prompt: &'a str,
        caller: &'a str,
    },
}

/// A built Lead launch. A headless launch may own a prompt file under the
/// notes dir, removed when this is dropped (after the run is reaped).
pub(crate) struct LeadLaunch {
    pub spec: crate::agent::LaunchSpec,
    #[allow(
        dead_code,
        reason = "held for its drop: removes the prompt file after the reap"
    )]
    prompt_file: Option<WakePromptFile>,
}

impl LeadLaunch {
    /// The prompt file the command reads, when the template uses
    /// `{prompt_file}`.
    #[allow(dead_code, reason = "read by tests; held for its drop")]
    pub(crate) fn prompt_file(&self) -> Option<&Path> {
        self.prompt_file.as_ref().map(|f| f.path.as_path())
    }
}

/// The launch spec for Lead tab `tab` of `group`.
pub(crate) fn launch_spec(
    cfg: &Config,
    group: &str,
    tab: usize,
) -> anyhow::Result<crate::agent::LaunchSpec> {
    let spec = launch_spec_with(cfg, LeadMode::Interactive { group, tab }, &real_host(cfg))
        .map(|launch| launch.spec);
    super::status::note_launch(&spec);
    spec
}

/// The launch of one headless Lead turn carrying `prompt` (the `lead.wake`
/// envelope): the harness's headless template, rendered with the same
/// quoting and prompt-file transport `agent_run` uses (the prompt file lives
/// under the notes dir), under the very same sandbox plan as a tab. Keep the
/// returned value alive until the process is reaped: it owns the prompt file.
/// `caller` labels this turn's token and must be unique to the turn.
pub(crate) fn headless_spec(
    cfg: &Config,
    prompt: &str,
    caller: &str,
) -> anyhow::Result<LeadLaunch> {
    launch_spec_with(cfg, LeadMode::Headless { prompt, caller }, &real_host(cfg))
}

fn real_host(cfg: &Config) -> LeadHost<'static> {
    LeadHost {
        daemon_owned: crate::handlers::startup::daemon_active(cfg),
        ..host_paths()
    }
}

/// The real host without the daemon probe (the mask set never reads it).
fn host_paths() -> LeadHost<'static> {
    LeadHost {
        sandbox_backend: &real_sandbox_backend,
        repo_roots: &registered_repo_roots,
        control_dirs: &control_dirs,
        mcp: &crate::lead::mcp::prepare,
        revoke_mcp: &revoke_mcp_token,
        daemon_owned: false,
        state_home: thegn_core::util::xdg_state_home(),
        data_home: xdg_home("XDG_DATA_HOME", ".local/share"),
        cache_home: xdg_home("XDG_CACHE_HOME", ".cache"),
        home: env_home(),
        account_home: crate::platform::account_home(),
        thegn_dir: thegn_core::util::thegn_dir(),
        config_path: Config::path(),
        agent_program: &which_program_at,
        current_exe: &current_exe,
    }
}

fn real_sandbox_backend() -> anyhow::Result<SandboxBackend> {
    crate::platform::lead_sandbox_available().map_err(anyhow::Error::msg)?;
    if cfg!(target_os = "linux") {
        Ok(SandboxBackend::Bwrap)
    } else if cfg!(target_os = "macos") {
        Ok(SandboxBackend::Seatbelt)
    } else {
        anyhow::bail!(
            "the Lead sandbox is unavailable on {}",
            std::env::consts::OS
        )
    }
}

pub(super) fn which_program_at(word: &str, cwd: &Path) -> Option<PathBuf> {
    let path = Path::new(word);
    if path.is_absolute() || word.contains('/') || word.contains('\\') {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        let path = path.canonicalize().ok()?;
        return thegn_core::util::is_executable_file(&path).then_some(path);
    }
    thegn_core::util::which_path(word).map(PathBuf::from)
}

fn current_exe() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

/// A launch that failed after the mint revokes only its own token: it shifted
/// no tab, so the close path's "this index and above" revoke would cut off
/// every running tab above it.
fn revoke_mcp_token(_cfg: &Config, caller: &str) {
    let result = (|| {
        let db = thegn_core::db::Db::open()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
            .unwrap_or(0);
        revoke_mcp_token_in(&db, &thegn_core::util::xdg_state_home(), now, caller)
    })();
    if let Err(error) = result {
        tracing::debug!(%caller, %error, "could not revoke Lead token after launch preflight failed");
    }
}

fn revoke_mcp_token_in(
    store: &dyn thegn_core::store::ControlStore,
    state_home: &Path,
    now: i64,
    caller: &str,
) -> anyhow::Result<usize> {
    crate::lead::mcp::revoke_launch_token_in(store, state_home, now, caller)
}

#[cfg(test)]
fn no_revoke_mcp(_: &Config, _: &str) {}

fn env_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// `$<var>` when absolute, else `$HOME/<fallback>` (the XDG rule).
fn xdg_home(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env_home().map(|h| h.join(fallback)))
        .unwrap_or_else(|| PathBuf::from("/nonexistent").join(fallback))
}

fn launch_spec_with(
    cfg: &Config,
    mode: LeadMode<'_>,
    host: &LeadHost<'_>,
) -> anyhow::Result<LeadLaunch> {
    let Some(lead) = cfg.lead.as_ref() else {
        bail!("the Lead is not configured: add a [lead] section naming an [[agents]] entry");
    };
    // Fail closed before touching the disk: no sandbox, no Lead, no host shell.
    let backend = (host.sandbox_backend)()?;
    let network = lead.network;
    if network == LeadNetwork::Host {
        bail!(HOST_NETWORK_REFUSED);
    }
    if lead
        .account
        .as_deref()
        .is_some_and(|a| !a.trim().is_empty())
    {
        bail!(
            "[lead] account is not supported yet: the Lead keeps its own private credential \
             home (log in once inside the Lead); remove [lead] account"
        );
    }

    // The notes dir is the only writable dir. Vet it against the repos BEFORE
    // creating it, through its canonical prospective path, so a notes_dir
    // pointed into a repo (directly or through a symlinked ancestor) never
    // creates anything there.
    let repo_roots = canonical_roots((host.repo_roots)().context(
        "the Lead could not read the registered repos to vet its sandbox; refusing to launch",
    )?);
    // The thegn config dir is guarded like a repo: a writable config.toml
    // (agents, gate_command) is host code execution.
    let mut guarded = repo_roots.clone();
    if let Some(dir) = Config::path().parent() {
        guarded.extend(canonical_roots(vec![dir.to_path_buf()]));
    }
    let notes = lead.notes_dir_resolved();
    let prospective = canonical_prospective(&notes);
    lead_sandbox::validate(
        &LeadMountPlan {
            writable: vec![prospective.clone()],
            chdir: prospective,
            ..LeadMountPlan::default()
        },
        &guarded,
    )
    .map_err(|why| anyhow::anyhow!("[lead] notes_dir: {why}"))?;
    if let Some(parent) = notes.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating the Lead notes dir parent {}", parent.display()))?;
    }
    thegn_core::fsperm::ensure_private_dir(&notes)
        .with_context(|| format!("creating the Lead notes dir {}", notes.display()))?;
    let notes = std::fs::canonicalize(&notes)
        .with_context(|| format!("resolving the Lead notes dir {}", notes.display()))?;

    crate::lead::skill::seed(cfg, &notes)?;
    let caller = match &mode {
        LeadMode::Interactive { group, tab } => crate::lead::mcp::tab_caller(group, *tab),
        LeadMode::Headless { caller, .. } => (*caller).to_string(),
    };
    // Only this Lead's own MCP file is re-exposed from the control dir, never
    // another tab's (or the wake turn's) token.
    let own_mcp = crate::lead::mcp::mcp_file_name(&caller);

    // The agent: its command (+ harness model flag), its secret-expanded env
    // overlay, then the MCP env, then the Lead's private harness home.
    let eff = thegn_core::agent_task::effective_agent(cfg, &lead.agent, None)
        .map_err(|e| anyhow::anyhow!("[lead] agent: {e}"))?;
    let (command, prompt_file) = match &mode {
        LeadMode::Interactive { .. } => (
            eff.interactive_command()
                .map_err(|e| anyhow::anyhow!("[lead] agent: {e}"))?,
            None,
        ),
        LeadMode::Headless { prompt, .. } => {
            let template = eff
                .headless_template()
                .map_err(|e| anyhow::anyhow!("[lead] agent: {e}"))?;
            render_headless(&template, prompt, &notes)?
        }
    };
    if host.home.is_none() {
        bail!("the Lead needs $HOME to locate the credentials it hides");
    }

    // The writable dirs: the notes dir, the private harness home and the
    // private MCP dir. The harness home is private to the Lead, never the
    // shared `~/.claude` (a hook or MCP entry written there would run
    // unsandboxed in the next worker session). A harness with no credential
    // home spec (pi) still relocates its state through
    // `lead_sandbox::private_home_env`; aider writes into its cwd, the notes
    // dir. The MCP dir holds the hub's upstream caches and OAuth state
    // (npm/uv/bun, mcp-remote): the read-only root would refuse them.
    let mut writable = vec![notes.clone()];
    let harness_home = ensure_harness_home(cfg, &host.state_home)?;
    if let Some((_, dir)) = &harness_home {
        writable.push(dir.clone());
    }
    let mcp_dir = ensure_mcp_dir(&host.state_home)?;
    writable.push(mcp_dir.clone());
    writable.dedup();

    // The masks (missing control and thegn dirs are created first, so a
    // socket or dir made later is still hidden), then the refusal of an agent
    // binary or thegn executable they would hide: a Lead whose `claude` or
    // `thegn mcp serve` cannot start inside is refused here, never launched
    // half-blind and never with a weaker plan.
    prepare_masks(host, cfg)?;
    let masks = mask_set(host, cfg)?;
    let kept = reexposed_repos(&repo_roots, &masks.state_dirs);
    refuse_masked_dirs_overlapping_reexposed_repos(&masks.dirs, &kept)?;
    let mut reexposed = writable.clone();
    reexposed.extend(kept.iter().cloned());
    let program_name = lead_program_arg(&command)?;
    let program = (host.agent_program)(&program_name, &notes);
    let current_exe = (host.current_exe)();
    for (what, path) in [
        ("agent binary", program.clone()),
        ("thegn executable", current_exe.clone()),
    ] {
        let Some(path) = path else { continue };
        if let Some((path, mask)) = hidden_binary(&path, &masks, &reexposed) {
            bail!(
                "the Lead's {what} {} is under {}, which the Lead sandbox hides; install it \
                 elsewhere (for example ~/.local/bin)",
                path.display(),
                mask.display()
            );
        }
    }

    // Mint after host admission checks. The cleanup guard revokes the pairing
    // if plan validation, argv parsing or Seatbelt rendering then fails.
    let mcp = (host.mcp)(cfg, &notes, &caller)?;
    let mut token_cleanup = McpTokenCleanup {
        cfg,
        caller: &caller,
        revoke: host.revoke_mcp,
        armed: true,
    };
    let mut env: Vec<(String, String)> = eff.expanded_env();
    env.extend(mcp.env.iter().cloned());
    env.push(("THEGN_CALLER".to_string(), caller.clone()));
    // Pushed after the agent env so it overrides any agent-env
    // `CLAUDE_CONFIG_DIR`.
    if let Some((var, dir)) = harness_home {
        env.push((var, dir.to_string_lossy().into_owned()));
    }
    env.extend(mcp_dir_env(&mcp_dir));

    let mut cmd = command;
    for arg in &mcp.agent_args {
        cmd.push(' ');
        cmd.push_str(&thegn_core::util::sh_quote(arg));
    }
    let MaskSet {
        dirs: masked,
        state_dirs: state_masked,
        files: masked_files,
        unset_env,
        config_reexposure,
    } = masks;
    let all_masks: Vec<PathBuf> = masked.iter().chain(&state_masked).cloned().collect();
    let mut readable = readable_under_masks(
        &mcp.readable,
        &all_masks,
        &[own_mcp.as_str(), crate::lead::mcp::CONTROL_ADDR_FILE],
    )?;
    let mut file_binds: Vec<(PathBuf, PathBuf)> = Vec::new();
    match config_reexposure {
        Some((src, dst)) if src == dst => readable.push(src),
        Some(pair) => file_binds.push(pair),
        None => {}
    }
    readable.extend(kept);

    // The network (THE-2220, THE-3086). The bridge owns the host listener for
    // exactly as long as its sandbox child runs.
    let listener_port = match network {
        LeadNetwork::Isolated => {
            let addr = mcp.control_addr.context(
                "the Lead's isolated network needs the daemon's Lead listener address; \
                 restart the daemon",
            )?;
            if addr.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) {
                bail!("the Lead control listener must use 127.0.0.1");
            }
            addr.port()
        }
        // Refused at the top of admission, before any filesystem state;
        // kept as an error (never a panic) so the arm stays exhaustive.
        LeadNetwork::Host => bail!(HOST_NETWORK_REFUSED),
    };
    let exe = current_exe.context("resolving thegn for the Lead network bridge")?;
    let runtime_dir = lead_runtime_dir(&host.state_home)?;
    let control_addr = format!("127.0.0.1:{listener_port}");
    // The host-mode bridge binds port zero once, immediately before spawning
    // Seatbelt, then substitutes the selected port into its profile and env.
    let proxy_port = match backend {
        SandboxBackend::Bwrap => 3128,
        SandboxBackend::Seatbelt => 0,
    };
    let proxy_url = format!("http://127.0.0.1:{proxy_port}");
    let mut set_env = [
        ("HTTP_PROXY", proxy_url.as_str()),
        ("HTTPS_PROXY", proxy_url.as_str()),
        ("ALL_PROXY", proxy_url.as_str()),
        ("http_proxy", proxy_url.as_str()),
        ("https_proxy", proxy_url.as_str()),
        ("all_proxy", proxy_url.as_str()),
        ("NO_PROXY", "127.0.0.1,localhost"),
        ("no_proxy", "127.0.0.1,localhost"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect::<Vec<_>>();
    set_env.push(("THEGN_CONTROL_ADDR".to_string(), control_addr.clone()));

    let plan = LeadMountPlan {
        writable,
        masked: {
            let mut masked = masked;
            if backend == SandboxBackend::Seatbelt
                && !lead.macos_keychain
                && let Some(home) = &host.home
            {
                masked.push(home.join("Library/Keychains"));
            }
            masked
        },
        state_masked,
        masked_files,
        readable,
        file_binds: {
            let mut binds = file_binds;
            if backend == SandboxBackend::Bwrap {
                binds.push((runtime_dir.clone(), PathBuf::from("/run/thegn-lead")));
            }
            binds
        },
        chdir: notes.clone(),
        // A headless turn is a plain child of the blocking thread that waits
        // on it for the whole run: it always dies with its parent.
        die_with_parent: matches!(mode, LeadMode::Headless { .. }) || !host.daemon_owned,
        sandbox_ids: None,
        unset_env,
        set_env,
        isolate_net: network == LeadNetwork::Isolated,
        new_session: false,
    };
    if let Err(why) = lead_sandbox::validate(&plan, &guarded) {
        if let Err(error) = std::fs::remove_dir(&runtime_dir) {
            tracing::debug!(path = %runtime_dir.display(), %error, "could not clean refused Lead network runtime directory");
        }
        bail!("the Lead sandbox was refused: {why}");
    }
    let argv = match backend {
        SandboxBackend::Bwrap => {
            let inner = thegn_core::shellinv::exec_argv(&thegn_core::util::shell(), &cmd);
            let relay = vec![
                exe.to_string_lossy().into_owned(),
                "__lead-netbridge".to_string(),
                "--proxy-port".to_string(),
                proxy_port.to_string(),
                "--control-port".to_string(),
                listener_port.to_string(),
                "--dir".to_string(),
                "/run/thegn-lead".to_string(),
                "--".to_string(),
            ];
            let mut sandbox_inner = relay;
            sandbox_inner.extend(inner);
            let sandboxed = lead_sandbox::bwrap_argv(&plan, &sandbox_inner)
                .map_err(|why| anyhow::anyhow!("the Lead sandbox was refused: {why}"))?;
            let sandboxed = wrap_lead_cpu(mode, &notes, sandboxed);
            let mut argv = vec![
                exe.to_string_lossy().into_owned(),
                "__lead-netbridge".to_string(),
                "--host".to_string(),
                "--dir".to_string(),
                runtime_dir.to_string_lossy().into_owned(),
                "--control-target".to_string(),
                format!("127.0.0.1:{listener_port}"),
                "--".to_string(),
            ];
            argv.extend(sandboxed);
            argv
        }
        SandboxBackend::Seatbelt => {
            let program = program.context("resolving the Lead agent executable for Seatbelt")?;
            env.push((
                "TMPDIR".to_owned(),
                runtime_dir.join("tmp").to_string_lossy().into_owned(),
            ));
            let mut inner = split_lead_argv(&cmd)
                .context("the macOS Lead command must be a simple argv without shell operators")?;
            let resolved = std::fs::canonicalize(&program).with_context(|| {
                format!("resolving the Lead agent executable {}", program.display())
            })?;
            anyhow::ensure!(
                resolved.is_absolute(),
                "the Lead agent executable must resolve to an absolute path"
            );
            let program = resolved;
            inner[0] = program.to_string_lossy().into_owned();
            let temp_dir = runtime_dir.join("tmp");
            let aliases = seatbelt_aliases(&plan, &temp_dir, host.home.as_deref(), &guarded);
            let profile = lead_sandbox::seatbelt_profile(
                &plan,
                &lead_sandbox::LeadSeatbeltNet {
                    proxy_port,
                    control_port: listener_port,
                    temp_dir: temp_dir.clone(),
                    runtime_dir: runtime_dir.clone(),
                },
                &aliases,
                host.home.as_deref(),
                &guarded,
                !lead.macos_keychain,
            )
            .map_err(|error| anyhow::anyhow!("rendering the Lead Seatbelt profile: {error}"))?;
            let mut sandboxed = vec![
                "/usr/bin/sandbox-exec".to_owned(),
                "-p".to_owned(),
                profile,
                "--".to_owned(),
            ];
            sandboxed.extend(inner);
            let sandboxed = wrap_lead_cpu(mode, &notes, sandboxed);
            let mut argv = vec![
                exe.to_string_lossy().into_owned(),
                "__lead-netbridge".to_string(),
                "--host".to_string(),
                "--direct-proxy".to_string(),
                "--proxy-port".to_string(),
                proxy_port.to_string(),
                "--dir".to_string(),
                runtime_dir.to_string_lossy().into_owned(),
            ];
            // Same set as `bwrap_argv`: includes the forge token names.
            for key in UNSET_ENV
                .iter()
                .chain(thegn_core::config_sandbox::GIT_TOKEN_ENV)
                .map(|key| (*key).to_owned())
                .chain(plan.unset_env.iter().cloned())
            {
                argv.extend(["--unset-env".to_owned(), key]);
            }
            argv.push("--".to_owned());
            argv.extend(sandboxed);
            argv
        }
    };
    tracing::debug!(
        target: "thegn::lead",
        backend = ?backend,
        network = network.as_str(),
        "the Lead sandbox is ready"
    );
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        env.push((key.to_string(), proxy_url.clone()));
    }
    env.push(("NO_PROXY".to_string(), "127.0.0.1,localhost".to_string()));
    env.push(("no_proxy".to_string(), "127.0.0.1,localhost".to_string()));
    env.push(("THEGN_CONTROL_ADDR".to_string(), control_addr.clone()));
    let launch = LeadLaunch {
        spec: crate::agent::LaunchSpec {
            argv,
            cwd: Some(notes),
            env,
            secret_env_file: None,
            backend: match backend {
                SandboxBackend::Bwrap => "bwrap",
                SandboxBackend::Seatbelt => "sandbox-exec",
            }
            .to_string(),
            warnings: Vec::new(),
            degraded: false,
            remote: false,
            provider_sandbox: false,
        },
        prompt_file,
    };
    token_cleanup.armed = false;
    Ok(launch)
}

struct McpTokenCleanup<'a> {
    cfg: &'a Config,
    caller: &'a str,
    revoke: &'a dyn Fn(&Config, &str),
    armed: bool,
}

impl Drop for McpTokenCleanup<'_> {
    fn drop(&mut self) {
        if self.armed {
            (self.revoke)(self.cfg, self.caller);
        }
    }
}

/// Split a shell-quoted command into argv without evaluating shell syntax.
/// This accepts the quoting emitted by the Lead's command and prompt helpers,
/// while refusing expansions and operators that would require a shell.
fn split_lead_argv(command: &str) -> Option<Vec<String>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        None,
        Single,
        Double,
    }
    let mut quote = Quote::None;
    let mut escaped = false;
    let mut started = false;
    let mut word = String::new();
    let mut argv = Vec::new();
    for ch in command.chars() {
        if escaped {
            word.push(ch);
            escaped = false;
            started = true;
            continue;
        }
        match quote {
            Quote::Single if ch == '\'' => quote = Quote::None,
            Quote::Single => word.push(ch),
            Quote::Double if ch == '"' => quote = Quote::None,
            Quote::Double if ch == '\\' => escaped = true,
            Quote::Double if matches!(ch, '$' | '`' | '\n' | '\r') => return None,
            Quote::Double => word.push(ch),
            Quote::None if ch == '\'' => {
                quote = Quote::Single;
                started = true;
            }
            Quote::None if ch == '"' => {
                quote = Quote::Double;
                started = true;
            }
            Quote::None if ch == '\\' => escaped = true,
            Quote::None if ch.is_whitespace() => {
                if started {
                    argv.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            Quote::None if matches!(ch, '|' | '&' | ';' | '<' | '>' | '$' | '`' | '(' | ')') => {
                return None;
            }
            Quote::None if ch.is_control() => return None,
            Quote::None => {
                word.push(ch);
                started = true;
            }
        }
    }
    if escaped || quote != Quote::None {
        return None;
    }
    if started {
        argv.push(word);
    }
    (!argv.is_empty()).then_some(argv)
}

/// Parse the command's first argv word without shell evaluation. A leading
/// environment assignment would make the actual program differ from argv[0]
/// and must not bypass the host-side hidden-binary check.
pub(super) fn lead_program_arg(command: &str) -> anyhow::Result<String> {
    let mut quote = None;
    let mut escaped = false;
    let mut end = command.len();
    for (index, ch) in command.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('"'), '\\') | (None, '\\') => escaped = true,
            (Some(_), _) => {}
            (None, '\'') => quote = Some('\''),
            (None, '"') => quote = Some('"'),
            (None, ch) if ch.is_whitespace() => {
                end = index;
                break;
            }
            _ => {}
        }
    }
    let argv = split_lead_argv(&command[..end])
        .context("the Lead command's program is not a supported argv word")?;
    let program = argv.first().context("the Lead command has no program")?;
    if let Some((name, _)) = program.split_once('=')
        && !name.is_empty()
        && name.bytes().enumerate().all(|(index, byte)| {
            byte == b'_' || byte.is_ascii_alphabetic() || (index > 0 && byte.is_ascii_digit())
        })
    {
        bail!("the Lead command must not start with an environment assignment");
    }
    Ok(program.clone())
}

fn lead_runtime_dir(state_home: &Path) -> anyhow::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let root = state_home.join("thegn/lead-net");
    std::fs::create_dir_all(&root)
        .with_context(|| format!("creating Lead network runtime root {}", root.display()))?;
    thegn_core::fsperm::ensure_private_dir(&root)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let path = root.join(format!(
        "{}-{nanos}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    // The host bridge creates this leaf immediately before launching bwrap.
    // Keeping it absent until then means a failed exec cannot leak a per-Lead
    // runtime directory.
    Ok(path)
}

fn seatbelt_aliases(
    plan: &LeadMountPlan,
    temp_dir: &Path,
    home: Option<&Path>,
    guarded_roots: &[PathBuf],
) -> lead_sandbox::LeadSeatbeltAliases {
    let mut paths = plan
        .masked
        .iter()
        .chain(&plan.state_masked)
        .chain(&plan.masked_files)
        .chain(&plan.readable)
        .chain(&plan.writable)
        .chain(plan.file_binds.iter().map(|(_, destination)| destination))
        .chain(std::iter::once(&plan.chdir))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    paths.extend(
        [
            "/dev/null",
            "/dev/zero",
            "/dev/tty",
            "/dev/fd",
            "/private/var/run/mDNSResponder",
        ]
        .map(PathBuf::from),
    );
    paths.insert(temp_dir.to_path_buf());
    if let Some(runtime_dir) = temp_dir.parent() {
        paths.insert(runtime_dir.to_path_buf());
    }
    if let Some(home) = home {
        paths.insert(home.to_path_buf());
    }
    paths.extend(guarded_roots.iter().cloned());
    lead_sandbox::LeadSeatbeltAliases {
        paths: paths
            .into_iter()
            .map(|path| {
                let canonical = canonical_prospective(&path);
                (path, canonical)
            })
            .collect(),
    }
}

fn wrap_lead_cpu(mode: LeadMode<'_>, notes: &Path, argv: Vec<String>) -> Vec<String> {
    match mode {
        LeadMode::Interactive { .. } => {
            thegn_core::sandbox_cpucap::wrap_uncontained_pane_argv(argv)
        }
        LeadMode::Headless { .. } => thegn_core::sandbox_cpucap::wrap_background_argv_tagged(
            argv,
            &thegn_core::sandbox_cpucap::ScopeTag {
                kind: thegn_core::sandbox_cpucap::ScopeKind::Agent,
                worktree: notes.to_string_lossy().into_owned(),
            },
        ),
    }
}

/// The notes-dir subdirectory holding headless prompt files.
const WAKE_PROMPT_DIR: &str = ".wake";

/// Render a headless template with `prompt` exactly as `agent_run` does:
/// `{prompt}` is shell-quoted by `substitute_command`; a `{prompt_file}`
/// template gets an owner-only file under the notes dir (inside the sandbox
/// at the same path) instead. Bounded like a queued agent's command.
fn render_headless(
    template: &str,
    prompt: &str,
    notes: &Path,
) -> anyhow::Result<(String, Option<WakePromptFile>)> {
    crate::agent_run::check_agent_payload(prompt).map_err(anyhow::Error::msg)?;
    let (vars, file) = if crate::agent_run::uses_prompt_file(template) {
        let dir = thegn_core::fsperm::ensure_private_dir_beneath(notes, Path::new(WAKE_PROMPT_DIR))
            .context("creating the Lead's prompt-file dir")?;
        let file = WakePromptFile::write(dir, prompt)?;
        let path = file
            .path
            .to_str()
            .context("{prompt_file}: the prompt file path is not valid UTF-8")?
            .to_string();
        (
            thegn_core::agent_task::TaskVars::new().set("prompt_file", path),
            Some(file),
        )
    } else {
        (thegn_core::agent_task::TaskVars::new(), None)
    };
    let command = thegn_core::agent_task::substitute_command(template, prompt, &vars)
        .map_err(|e| anyhow::anyhow!("[lead] agent: headless template: {e}"))?;
    if command.len() > crate::agent_run::MAX_RENDERED_COMMAND_BYTES {
        bail!("[lead] agent: the headless Lead command exceeds the safe argument limit");
    }
    Ok((command, file))
}

/// An owner-only prompt file under the notes dir, removed on drop.
struct WakePromptFile {
    dir: thegn_core::fsperm::PrivateDir,
    name: String,
    path: PathBuf,
}

impl WakePromptFile {
    fn write(dir: thegn_core::fsperm::PrivateDir, prompt: &str) -> anyhow::Result<Self> {
        use std::io::Write as _;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("prompt-{}-{nanos}-{seq}", std::process::id());
        let mut file = dir
            .create_owner_only_exclusive(&name)
            .context("creating the Lead's prompt file")?;
        let path = dir.path().join(&name);
        let guard = Self { dir, name, path };
        file.write_all(prompt.as_bytes())
            .and_then(|()| file.flush())
            .context("writing the Lead's prompt file")?;
        Ok(guard)
    }
}

impl Drop for WakePromptFile {
    fn drop(&mut self) {
        if let Err(error) = self.dir.remove_file(&self.name) {
            tracing::debug!(%error, "unable to remove the Lead's prompt file");
        }
    }
}

/// A control dir to mask. Under `/tmp` it is already covered by the private
/// tmpfs. A missing one is created owner-only so a socket the daemon binds
/// there later is still hidden (a tmpfs needs an existing mount point under
/// the read-only root). A non-directory cannot take a tmpfs: refused.
fn prepare_mask_dir(dir: &Path) -> anyhow::Result<Option<PathBuf>> {
    if !dir.is_absolute() || dir.starts_with("/tmp") {
        return Ok(None);
    }
    match std::fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => bail!(
            "the Lead sandbox cannot mask {}: not a directory; refusing to launch",
            dir.display()
        ),
        Err(_) => thegn_core::fsperm::ensure_private_dir(dir).with_context(|| {
            format!(
                "creating the control dir {} to mask it from the Lead",
                dir.display()
            )
        })?,
    }
    Ok(Some(
        std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()),
    ))
}

/// The MCP plan's readable paths that a mask would hide: re-bound read-only.
/// Only regular files qualify; re-exposing anything else under a mask (a
/// socket, a directory of sockets) would undo the mask. A directory (the
/// Lead control dir, now beneath the masked state dir) is expanded to the
/// regular files directly inside it; any other entry stays hidden. Any
/// other non-file path is refused.
/// Only files named in `keep` are taken from an expanded directory (the
/// Lead's own MCP file and the listener address, never another Lead's).
fn readable_under_masks(
    readable: &[PathBuf],
    masked: &[PathBuf],
    keep: &[&str],
) -> anyhow::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for path in readable {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if !masked.iter().any(|m| path.starts_with(m)) {
            continue;
        }
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            let mut files: Vec<PathBuf> = std::fs::read_dir(&path)
                .with_context(|| format!("listing {} to re-expose it", path.display()))?
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .filter(|e| e.file_name().to_str().is_some_and(|n| keep.contains(&n)))
                .map(|e| e.path())
                .collect();
            files.sort();
            out.extend(files);
            continue;
        }
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            bail!(
                "the Lead sandbox cannot re-expose {} under a masked control dir: only regular \
                 files may be; refusing to launch",
                path.display()
            );
        }
        out.push(path);
    }
    Ok(out)
}

/// Hide a `file:` secret ref's file (and its resolved target when that
/// differs) behind `/dev/null`, at every path the resolver tries
/// (`secret::file_ref_candidates`: a `~` path at the account home first, then
/// at `$HOME`). Missing paths and directories are skipped.
fn hide_secret_file(
    path: &str,
    account_home: Option<&Path>,
    env_home: &Path,
    masked_files: &mut Vec<PathBuf>,
) {
    for candidate in crate::secret::file_ref_candidates(path.trim(), account_home, env_home) {
        let path = PathBuf::from(candidate);
        if !path.is_absolute() || !std::fs::metadata(&path).is_ok_and(|m| !m.is_dir()) {
            continue;
        }
        if let Ok(target) = std::fs::canonicalize(&path)
            && target != path
        {
            masked_files.push(target);
        }
        masked_files.push(path);
    }
}

/// The roots the Lead sandbox masks, for `thegn doctor` and `thegn lead
/// login`: every masked dir and file on the real host. Read-only: a mask the
/// launch would create is listed only once it exists.
#[allow(dead_code, reason = "read by doctor (b161 lane 9)")]
pub(crate) fn masked_roots(cfg: &Config) -> anyhow::Result<Vec<PathBuf>> {
    Ok(mask_set(&host_paths(), cfg)?.roots())
}

/// Key files, forge tokens and credentials under `$HOME`: the Lead never
/// pushes and the read-only root would otherwise expose them. Masked together
/// with every `sandbox_hidden::STANDARD_CREDENTIAL_PATHS` entry (the portable
/// credential list a `standard` pane hides on every platform: cloud CLI
/// logins, token files, password stores, keyrings and portable browser
/// profiles). The macOS-only `MACOS_CREDENTIAL_PATHS` and configurable Atuin
/// credential directories are not in this list.
const HOME_CREDENTIALS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".config/gh",
    ".config/glab-cli",
    ".git-credentials",
    ".netrc",
    // The owner's mcp-remote OAuth tokens (the Lead has its own) and npm
    // registry auth tokens (read by npx inside the Lead).
    ".mcp-auth",
    ".npmrc",
];

/// The private MCP dir beneath the harness homes (`lead-harness/mcp`): the
/// hub's upstream caches and OAuth state, writable by the Lead only.
const MCP_DIR_NAME: &str = "mcp";

/// What the Lead sandbox hides, computed without touching the disk beyond
/// metadata reads (the launch creates missing mount points first, in
/// (`prepare_masks`).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct MaskSet {
    /// Control-socket dirs and credential dirs (tmpfs).
    pub dirs: Vec<PathBuf>,
    /// thegn's state/data/cache dirs, its home, the shared harness homes and
    /// the config dir (tmpfs; the private dirs are re-exposed beneath them).
    pub state_dirs: Vec<PathBuf>,
    /// Files bound to `/dev/null`.
    pub files: Vec<PathBuf>,
    /// Secret env vars unset inside.
    pub unset_env: Vec<String>,
    /// `(source, in-sandbox path)` of `config.toml` beneath the masked dir.
    config_reexposure: Option<(PathBuf, PathBuf)>,
}

impl MaskSet {
    /// Every masked dir and file.
    pub(crate) fn roots(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = self
            .dirs
            .iter()
            .chain(&self.state_dirs)
            .chain(&self.files)
            .cloned()
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// The side-effecting half of the masks: a missing control dir, and thegn's
/// own state/data/cache dirs and home, are created owner-only (a tmpfs needs a
/// mount point under the read-only root, and a dir thegn creates later would
/// otherwise show through until the Lead restarts). A control path that is
/// not a directory is refused.
fn prepare_masks(host: &LeadHost<'_>, cfg: &Config) -> anyhow::Result<()> {
    let mut control = (host.control_dirs)(cfg);
    control.sort();
    control.dedup();
    let mut prepared: Vec<PathBuf> = Vec::new();
    for dir in control {
        if prepared.iter().any(|m| dir.starts_with(m)) {
            continue;
        }
        if let Some(dir) = prepare_mask_dir(&dir)? {
            prepared.push(dir);
        }
    }
    let Some(home) = host.home.as_deref() else {
        return Ok(());
    };
    let candidates = lead_sandbox::state_masks(
        &host.state_home,
        &host.data_home,
        &host.cache_home,
        home,
        &host.thegn_dir,
    );
    let created_when_missing = [
        host.state_home.join("thegn"),
        host.data_home.join("thegn"),
        host.cache_home.join("thegn"),
        host.thegn_dir.clone(),
    ];
    for dir in created_when_missing {
        if !dir.is_absolute() || dir.starts_with("/tmp") || !candidates.contains(&dir) {
            continue;
        }
        if std::fs::symlink_metadata(&dir).is_err() {
            thegn_core::fsperm::ensure_private_dir(&dir)
                .with_context(|| format!("creating {} to mask it from the Lead", dir.display()))?;
        }
    }
    Ok(())
}

/// The mask set for `host`: control-socket dirs, host sockets, `$HOME`
/// credentials, thegn's state/data/cache dirs and home, the shared harness
/// homes, the config dir and the secret files. Canonical, parents first; only
/// what exists is masked. The launch and `masked_roots` share it.
fn mask_set(host: &LeadHost<'_>, cfg: &Config) -> anyhow::Result<MaskSet> {
    mask_set_for_platform(host, cfg, std::env::consts::OS)
}

fn mask_set_for_platform(
    host: &LeadHost<'_>,
    cfg: &Config,
    platform: &str,
) -> anyhow::Result<MaskSet> {
    let home = host
        .home
        .as_deref()
        .context("the Lead needs $HOME to locate the credentials it hides")?;
    let mut control = (host.control_dirs)(cfg);
    control.sort();
    control.dedup();
    let mut masked: Vec<PathBuf> = Vec::new();
    for dir in control {
        if !dir.is_absolute() || (platform == "linux" && dir.starts_with("/tmp")) {
            continue;
        }
        if masked.iter().any(|m| dir.starts_with(m)) {
            continue;
        }
        if std::fs::metadata(&dir).is_ok_and(|m| m.is_dir()) {
            masked.push(std::fs::canonicalize(&dir).unwrap_or(dir));
        }
    }
    let mut masked_files = HOST_SOCKETS
        .iter()
        .map(PathBuf::from)
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| !m.is_dir()))
        .collect::<Vec<_>>();
    for c in HOME_CREDENTIALS
        .iter()
        .chain(thegn_core::sandbox_hidden::STANDARD_CREDENTIAL_PATHS)
    {
        let path = home.join(c);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                let dir = std::fs::canonicalize(&path).unwrap_or(path);
                if !masked.iter().any(|m| dir.starts_with(m)) {
                    masked.push(dir);
                }
            }
            Ok(_) => {
                let target = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                let target_masked = masked.iter().any(|m| target.starts_with(m));
                if !target_masked && !masked_files.contains(&target) {
                    masked_files.push(target);
                }
                if !target_masked
                    && !masked.iter().any(|m| path.starts_with(m))
                    && !masked_files.contains(&path)
                {
                    masked_files.push(path);
                }
            }
            Err(_) => {}
        }
    }
    // thegn's own state/data/cache dirs, its home, the legacy pre-rename
    // dirs and the shared harness homes (THE-2221): canonical, parents
    // first. The notes dir, the private harness home, the MCP dir and the MCP
    // files are re-exposed after them (bwrap binds every source from the host
    // root and creates the mount points inside the tmpfs).
    let mut state_masked: Vec<PathBuf> = Vec::new();
    let mut candidates = lead_sandbox::state_masks(
        &host.state_home,
        &host.data_home,
        &host.cache_home,
        home,
        &host.thegn_dir,
    );
    candidates.sort();
    candidates.dedup();
    for dir in candidates {
        if !dir.is_absolute() || (platform == "linux" && dir.starts_with("/tmp")) {
            continue;
        }
        if !std::fs::metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
        // Keep nested state masks too: a later re-exposed repo beneath an
        // outer mask needs them to re-apply the nested mask after its bind.
        if !state_masked.contains(&dir) {
            state_masked.push(dir);
        }
    }
    for file in lead_sandbox::state_masked_files(home) {
        if std::fs::metadata(&file).is_ok_and(|m| !m.is_dir()) {
            masked_files.push(file);
        }
    }
    // The config dir holds signing keys, secret files and backups that may
    // carry old literal tokens: masked, with only `config.toml` re-exposed.
    // `(source, in-sandbox path)`: a config.toml symlinked out of the dir
    // (a store path) is bound back at its place inside the mask.
    let mut config_reexposure: Option<(PathBuf, PathBuf)> = None;
    if let Some(dir) = host.config_path.parent()
        && std::fs::metadata(dir).is_ok_and(|m| m.is_dir())
    {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if !state_masked.contains(&dir) {
            state_masked.push(dir.clone());
        }
        if std::fs::metadata(&host.config_path).is_ok_and(|m| m.is_file())
            && let (Ok(src), Some(name)) = (
                std::fs::canonicalize(&host.config_path),
                host.config_path.file_name(),
            )
        {
            config_reexposure = Some((src, dir.join(name)));
        }
    }
    // Files named by `file:` secret refs read as empty, at both the named
    // path and its resolved target; `env:` refs of the push and inbox
    // secrets are unset (both halves of a phone approval must stay out of
    // the Lead's reach).
    let mut unset_env: Vec<String> = Vec::new();
    for field in thegn_core::secret_scan::secret_refs(cfg) {
        if let thegn_core::secretref::SecretRef::File { path } = &field.reference {
            hide_secret_file(path, host.account_home.as_deref(), home, &mut masked_files);
        }
    }
    let push = &cfg.notifications.push;
    let push_secrets = std::iter::once(&push.token)
        .chain(std::iter::once(&push.inbox.inbox_secret))
        .chain(push.sinks.iter().map(|sink| &sink.token));
    for raw in push_secrets {
        if raw.trim().is_empty() {
            continue;
        }
        match thegn_core::secretref::SecretRef::parse(raw, thegn_core::secretref::BareAs::Literal) {
            thegn_core::secretref::SecretRef::Env { var } if !var.is_empty() => {
                if !unset_env.contains(&var) {
                    unset_env.push(var);
                }
            }
            thegn_core::secretref::SecretRef::File { path } => {
                hide_secret_file(&path, host.account_home.as_deref(), home, &mut masked_files);
            }
            _ => {}
        }
    }
    masked_files.sort();
    masked_files.dedup();
    Ok(MaskSet {
        dirs: masked,
        state_dirs: state_masked,
        files: masked_files,
        unset_env,
        config_reexposure,
    })
}

/// `thegn_dir()/worktrees` is the default worktree root: every registered
/// repo beneath a state mask comes back read-only (never writable). Outermost
/// only.
/// Refuse a launch when a masked directory overlaps a repo that comes back
/// read-only beneath a state mask: `normalize_masks` drops the inner tmpfs
/// under its parent mask, so the repo re-bind would expose the credentials
/// again.
fn refuse_masked_dirs_overlapping_reexposed_repos(
    dirs: &[PathBuf],
    kept: &[PathBuf],
) -> anyhow::Result<()> {
    for dir in dirs {
        if let Some(repo) = kept
            .iter()
            .find(|repo| dir.starts_with(repo) || repo.starts_with(dir))
        {
            bail!(
                "the Lead sandbox cannot re-expose the repo {} read-only while it overlaps the \
                 masked directory {}; move the credential directory outside the repo or \
                 unregister it",
                repo.display(),
                dir.display()
            );
        }
    }
    Ok(())
}

fn reexposed_repos(repo_roots: &[PathBuf], state_masked: &[PathBuf]) -> Vec<PathBuf> {
    let mut repos: Vec<PathBuf> = repo_roots
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .filter(|root| {
            state_masked
                .iter()
                .any(|m| root.starts_with(m) && root != m)
        })
        .collect();
    repos.sort();
    repos.dedup();
    let mut kept: Vec<PathBuf> = Vec::new();
    for root in repos {
        if !kept.iter().any(|k| root.starts_with(k)) {
            kept.push(root);
        }
    }
    kept
}

/// `path` (canonicalized) and the mask hiding it, when a mask covers it and no
/// re-exposed path brings it back.
fn hidden_binary(
    path: &Path,
    masks: &MaskSet,
    reexposed: &[PathBuf],
) -> Option<(PathBuf, PathBuf)> {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if reexposed.iter().any(|r| path.starts_with(r)) {
        return None;
    }
    let mask = masks.roots().into_iter().find(|m| path.starts_with(m))?;
    Some((path, mask))
}

/// The harness-home env var and the dir (relative to `$XDG_STATE_HOME`) of
/// `harness`'s private Lead home, when the harness has one.
fn harness_home_spec(harness: &str) -> Option<(&'static str, PathBuf)> {
    let h = thegn_core::harness::harness(harness)?;
    let var = h
        .home()
        .map(|s| s.home_env)
        .filter(|e| !e.is_empty())
        .or_else(|| lead_sandbox::private_home_env(h.id()))?;
    let rel = Path::new("thegn")
        .join(lead_sandbox::HARNESS_HOME_DIR)
        .join(h.id());
    Some((var, rel))
}

/// The env var and dir of the configured Lead agent's private harness home
/// beneath `state_home` (not created). `thegn lead login` and the launch
/// point the agent at the same place.
pub(crate) fn harness_home_env(cfg: &Config, state_home: &Path) -> Option<(String, PathBuf)> {
    let lead = cfg.lead.as_ref()?;
    let eff = thegn_core::agent_task::effective_agent(cfg, &lead.agent, None).ok()?;
    let (var, rel) = harness_home_spec(&eff.harness)?;
    Some((var.to_string(), state_home.join(rel)))
}

/// Create (owner-only) and resolve the configured Lead agent's private
/// harness home (`harness_home_env`) beneath `state_home`: `(env var,
/// canonical dir)`, or `None` for a harness with no home to relocate. The
/// launch and `thegn lead login` both go through here.
pub(crate) fn ensure_harness_home(
    cfg: &Config,
    state_home: &Path,
) -> anyhow::Result<Option<(String, PathBuf)>> {
    let Some((var, dir)) = harness_home_env(cfg, state_home) else {
        return Ok(None);
    };
    let rel = dir
        .strip_prefix(state_home)
        .context("the Lead's private harness home is outside $XDG_STATE_HOME")?;
    let dir = thegn_core::fsperm::ensure_private_dir_beneath(state_home, rel)
        .context("creating the Lead's private harness home")?;
    let dir =
        std::fs::canonicalize(dir.path()).context("resolving the Lead's private harness home")?;
    Ok(Some((var, dir)))
}

/// Create (owner-only) and resolve the Lead's private MCP dir,
/// `$XDG_STATE_HOME/thegn/lead-harness/mcp`.
pub(crate) fn ensure_mcp_dir(state_home: &Path) -> anyhow::Result<PathBuf> {
    let rel = Path::new("thegn")
        .join(lead_sandbox::HARNESS_HOME_DIR)
        .join(MCP_DIR_NAME);
    let dir = thegn_core::fsperm::ensure_private_dir_beneath(state_home, &rel)
        .context("creating the Lead's private MCP dir")?;
    std::fs::canonicalize(dir.path()).context("resolving the Lead's private MCP dir")
}

/// The env pointing the MCP servers' package caches and OAuth state at the
/// private MCP dir `dir`.
pub(crate) fn mcp_dir_env(dir: &Path) -> Vec<(String, String)> {
    let at = |sub: &str| dir.join(sub).to_string_lossy().into_owned();
    vec![
        ("npm_config_cache".to_string(), at("npm")),
        ("UV_CACHE_DIR".to_string(), at("uv")),
        ("BUN_INSTALL_CACHE_DIR".to_string(), at("bun")),
        ("MCP_REMOTE_CONFIG_DIR".to_string(), at("mcp-auth")),
        (
            "THEGN_LEAD_MCP_HOME".to_string(),
            dir.to_string_lossy().into_owned(),
        ),
    ]
}

/// Every control-socket location: the daemon socket dir, the state run dir,
/// the parent of every control-socket candidate, and `$XDG_RUNTIME_DIR` as a
/// whole (it also holds the user bus and the podman/systemd sockets).
pub(crate) fn control_dirs(cfg: &Config) -> Vec<PathBuf> {
    let state_dir = thegn_core::util::xdg_state_home().join("thegn");
    let mut dirs = Vec::new();
    if let Some(dir) =
        crate::daemon::control_publish::socket_dir(&crate::daemon::socket_path(&cfg.daemon))
    {
        dirs.push(dir);
    }
    dirs.push(crate::daemon::control_publish::run_dir(&state_dir));
    for socket in crate::daemon::control_publish::control_socket_candidates(&cfg.daemon) {
        if let Some(dir) = crate::daemon::control_publish::socket_dir(&socket) {
            dirs.push(dir);
        }
    }
    if let Some(run) = std::env::var_os("XDG_RUNTIME_DIR").filter(|r| !r.is_empty()) {
        dirs.push(PathBuf::from(run));
    }
    dirs
}

/// Every registered repo root and local worktree, from the state DB.
fn registered_repo_roots() -> anyhow::Result<Vec<PathBuf>> {
    use thegn_core::store::WorkspaceStore;
    let db = thegn_core::db::Db::open()?;
    let mut roots: Vec<PathBuf> = db
        .workspaces()?
        .into_iter()
        .map(|w| PathBuf::from(w.repo_path))
        .collect();
    roots.extend(db.known_repos()?.into_iter().map(PathBuf::from));
    roots.extend(
        db.worktrees()?
            .into_iter()
            .filter(|w| w.location.trim().is_empty())
            .flat_map(|w| [PathBuf::from(w.worktree), PathBuf::from(w.repo_root)]),
    );
    Ok(roots)
}

/// Roots as given plus their canonical forms (a symlinked repo path must not
/// let a writable bind slip past the comparison). Non-absolute and empty
/// entries are dropped.
fn canonical_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in roots {
        if !root.is_absolute() {
            continue;
        }
        if let Ok(canonical) = std::fs::canonicalize(&root) {
            out.push(canonical);
        }
        out.push(root);
    }
    out.sort();
    out.dedup();
    out
}

/// Where `path` will resolve once created: its nearest existing ancestor,
/// canonicalized, joined with the missing tail.
fn canonical_prospective(path: &Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(canonical) = std::fs::canonicalize(cur) {
            let mut out = canonical;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seatbelt_command_parser_keeps_quoted_arguments_and_rejects_shell_syntax() {
        assert_eq!(
            split_lead_argv("claude --name 'hello world' --mcp-config 'a'\\''b'").unwrap(),
            vec![
                "claude".to_owned(),
                "--name".to_owned(),
                "hello world".to_owned(),
                "--mcp-config".to_owned(),
                "a'b".to_owned(),
            ]
        );
        assert!(split_lead_argv("claude && touch marker").is_none());
        assert!(split_lead_argv("claude $HOME").is_none());
        assert_eq!(
            lead_program_arg("'/opt/My Tools/claude' --flag").unwrap(),
            "/opt/My Tools/claude"
        );
        assert_eq!(
            lead_program_arg("claude --add-dir \"$HOME/notes\"").unwrap(),
            "claude"
        );
        assert!(lead_program_arg("FOO=1 claude").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn explicit_program_lookup_uses_launch_cwd_and_requires_executable_files() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("notes");
        let bin = cwd.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let program = bin.join("claude");
        std::fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(which_program_at("bin/claude", &cwd), Some(program));
        std::fs::set_permissions(
            cwd.join("bin/claude"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert_eq!(which_program_at("bin/claude", &cwd), None);
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        cfg: Config,
        config_path: PathBuf,
        /// The Lead listener address the injected MCP plan reports.
        listener: Option<std::net::SocketAddr>,
        /// What the injected `PATH` lookup and `current_exe` answer.
        program: Option<PathBuf>,
        /// Optional exact word expected by the injected program resolver.
        program_word: Option<String>,
        exe: Option<PathBuf>,
    }

    fn fixture() -> Fixture {
        // outside /tmp: the Lead's private /tmp swallows masks there
        let tmp = tempfile::Builder::new()
            .prefix(".lead-launch-test-")
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let config_path = root.join("config/thegn/config.toml");
        let exe = root.join("thegn-fixture");
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        let cfg = Config {
            agents: vec![toml::from_str("name = \"lead-agent\"\ncommand = \"true\"").unwrap()],
            lead: Some(thegn_core::config_lead::LeadConfig {
                agent: "lead-agent".into(),
                notes_dir: Some(root.join("notes")),
                // Synthetic launches use the admitted isolated policy.
                network: LeadNetwork::Isolated,
                ..Default::default()
            }),
            ..Config::default()
        };
        Fixture {
            _tmp: tmp,
            root,
            cfg,
            config_path,
            listener: Some("127.0.0.1:4242".parse().unwrap()),
            program: None,
            program_word: None,
            exe: Some(exe),
        }
    }

    fn isolated(fx: &mut Fixture) {
        if let Some(lead) = fx.cfg.lead.as_mut() {
            lead.network = LeadNetwork::Isolated;
        }
        fx.listener = Some("127.0.0.1:4242".parse().unwrap());
    }

    fn run(
        fx: &Fixture,
        bwrap: bool,
        repos: Vec<PathBuf>,
        control: Vec<PathBuf>,
    ) -> anyhow::Result<crate::agent::LaunchSpec> {
        run_mode(
            fx,
            LeadMode::Interactive {
                group: "lead",
                tab: 0,
            },
            bwrap,
            repos,
            control,
        )
        .map(|launch| launch.spec)
    }

    fn run_mode(
        fx: &Fixture,
        mode: LeadMode<'_>,
        bwrap: bool,
        repos: Vec<PathBuf>,
        control: Vec<PathBuf>,
    ) -> anyhow::Result<LeadLaunch> {
        let backend = if bwrap {
            Ok(SandboxBackend::Bwrap)
        } else {
            Err(NO_BWRAP.to_owned())
        };
        run_mode_backend(fx, mode, backend, repos, control)
    }

    fn run_mode_backend(
        fx: &Fixture,
        mode: LeadMode<'_>,
        backend: Result<SandboxBackend, String>,
        repos: Vec<PathBuf>,
        control: Vec<PathBuf>,
    ) -> anyhow::Result<LeadLaunch> {
        let available = move || backend.clone().map_err(anyhow::Error::msg);
        let roots = move || -> anyhow::Result<Vec<PathBuf>> { Ok(repos.clone()) };
        let dirs = move |_: &Config| control.clone();
        let listener = fx.listener;
        let mcp =
            move |_: &Config, _: &Path, _: &str| -> anyhow::Result<crate::lead::mcp::LeadMcpPlan> {
                Ok(crate::lead::mcp::LeadMcpPlan {
                    control_addr: listener,
                    ..Default::default()
                })
            };
        let program = fx.program.clone();
        let expected = fx.program_word.clone();
        let agent_program = move |word: &str, _: &Path| {
            if expected.as_deref().is_none_or(|expected| expected == word) {
                program.clone()
            } else {
                None
            }
        };
        let exe = fx.exe.clone();
        let current_exe = move || exe.clone();
        launch_spec_with(
            &fx.cfg,
            mode,
            &LeadHost {
                sandbox_backend: &available,
                repo_roots: &roots,
                control_dirs: &dirs,
                mcp: &mcp,
                revoke_mcp: &no_revoke_mcp,
                daemon_owned: true,
                state_home: fx.root.join("state"),
                data_home: fx.root.join("data"),
                cache_home: fx.root.join("cache"),
                home: Some(fx.root.join("home")),
                account_home: None,
                thegn_dir: fx.root.join("thegn-home"),
                config_path: fx.config_path.clone(),
                agent_program: &agent_program,
                current_exe: &current_exe,
            },
        )
    }

    fn headless(fx: &Fixture, prompt: &str, bwrap: bool) -> anyhow::Result<LeadLaunch> {
        let caller = "lead:wake/t1";
        run_mode(
            fx,
            LeadMode::Headless { prompt, caller },
            bwrap,
            vec![],
            vec![],
        )
    }

    #[test]
    fn launch_cleanup_callback_revokes_failed_tab_and_preserves_higher_running_tab() {
        use thegn_core::store::ControlStore;

        let mut fx = fixture();
        isolated(&mut fx);
        let db = thegn_core::db::Db::open_memory().unwrap();
        let state_home = fx.root.join("state");
        let ro = thegn_core::control::ScopeSet::of(&[thegn_core::control::Scope::Read]);
        for label in ["lead:lead/0", "lead:lead/1", "lead:lead/2"] {
            let token = crate::lead::mcp::mint_lead_token(&db, ro, 1, label, 0).unwrap();
            assert!(!token.token.is_empty());
        }
        let ctl = crate::lead::mcp::control_dir_in(&state_home).unwrap();
        for label in ["lead:lead/0", "lead:lead/2"] {
            ctl.write_owner_only_atomic(&crate::lead::mcp::mcp_file_name(label), b"{}")
                .unwrap();
        }

        let mcp = |_: &Config, _: &Path, caller: &str| {
            let token = crate::lead::mcp::mint_lead_token(&db, ro, 2, caller, 0)?;
            assert!(!token.token.is_empty());
            ctl.write_owner_only_atomic(&crate::lead::mcp::mcp_file_name(caller), b"{}")?;
            Ok(crate::lead::mcp::LeadMcpPlan {
                // The invalid address fails after the token has been minted
                // and the launch cleanup guard has been armed.
                control_addr: Some("0.0.0.0:4242".parse().unwrap()),
                ..Default::default()
            })
        };
        let revoke = |_: &Config, caller: &str| {
            let revoked = revoke_mcp_token_in(&db, &state_home, 3, caller).unwrap();
            assert_eq!(revoked, 1);
        };
        let backend = || Ok(SandboxBackend::Bwrap);
        let roots = || Ok(Vec::new());
        let control_dirs = |_: &Config| Vec::new();
        let program = fx.program.clone();
        let agent_program = move |_: &str, _: &Path| program.clone();
        let exe = fx.exe.clone();
        let current_exe = move || exe.clone();
        let result = launch_spec_with(
            &fx.cfg,
            LeadMode::Interactive {
                group: "lead",
                tab: 1,
            },
            &LeadHost {
                sandbox_backend: &backend,
                repo_roots: &roots,
                control_dirs: &control_dirs,
                mcp: &mcp,
                revoke_mcp: &revoke,
                daemon_owned: true,
                state_home: state_home.clone(),
                data_home: fx.root.join("data"),
                cache_home: fx.root.join("cache"),
                home: Some(fx.root.join("home")),
                account_home: None,
                thegn_dir: fx.root.join("thegn-home"),
                config_path: fx.root.join("config/thegn/config.toml"),
                agent_program: &agent_program,
                current_exe: &current_exe,
            },
        );
        assert!(
            result.is_err(),
            "the injected non-loopback listener must fail"
        );

        let mut live: Vec<String> = db
            .pairings()
            .unwrap()
            .into_iter()
            .filter(|row| row.revoked_at.is_none())
            .map(|row| row.label)
            .collect();
        live.sort();
        assert_eq!(live, ["lead:lead/0", "lead:lead/2"]);
        assert!(
            ctl.path()
                .join(crate::lead::mcp::mcp_file_name("lead:lead/0"))
                .exists()
        );
        assert!(
            !ctl.path()
                .join(crate::lead::mcp::mcp_file_name("lead:lead/1"))
                .exists()
        );
        assert!(
            ctl.path()
                .join(crate::lead::mcp::mcp_file_name("lead:lead/2"))
                .exists()
        );
    }

    fn set_agent(fx: &mut Fixture, toml_entry: &str) {
        fx.cfg.agents = vec![toml::from_str(toml_entry).unwrap()];
    }

    /// The shell command bwrap runs (the last argv element).
    fn inner_command(spec: &crate::agent::LaunchSpec) -> String {
        spec.argv.last().cloned().unwrap_or_default()
    }

    #[test]
    fn headless_spec_without_bwrap_bails_and_creates_nothing() {
        let fx = fixture();
        let err = headless(&fx, "hi", false).err().expect("refused");
        assert_eq!(err.to_string(), NO_BWRAP);
        assert!(!fx.root.join("notes").exists());
    }

    #[test]
    fn headless_spec_without_lead_config_bails() {
        let mut fx = fixture();
        fx.cfg.lead = None;
        let err = headless(&fx, "hi", true).err().expect("refused");
        assert!(err.to_string().contains("[lead]"), "{err}");
    }

    #[test]
    fn headless_spec_wraps_the_same_bwrap_plan_as_a_tab() {
        let fx = fixture();
        let sock_dir = fx.root.join("run-sock");
        std::fs::create_dir_all(&sock_dir).unwrap();
        let tab = run(&fx, true, vec![], vec![sock_dir.clone()]).unwrap();
        let wake = run_mode(
            &fx,
            LeadMode::Headless {
                prompt: "go",
                caller: "lead:wake/t1",
            },
            true,
            vec![],
            vec![sock_dir.clone()],
        )
        .unwrap()
        .spec;
        let notes_s = fx.root.join("notes").display().to_string();
        let sock_s = sock_dir.display().to_string();
        assert_eq!(wake.backend, "bwrap");
        assert!(has(&wake.argv, &["--ro-bind", "/", "/"]), "{:?}", wake.argv);
        assert!(has(&wake.argv, &["--bind", &notes_s, &notes_s]));
        assert!(has(&wake.argv, &["--tmpfs", &sock_s]));
        assert!(has(&wake.argv, &["--chdir", &notes_s]));
        assert!(
            wake.argv.iter().any(|a| a == "--die-with-parent"),
            "a headless turn dies with its waiting thread"
        );
        // Every mount, mask and unset of the tab is present in the wake argv.
        let mounts = |argv: &[String]| -> Vec<String> {
            let b = argv.iter().position(|a| a == "bwrap").unwrap();
            // bwrap's command separator.
            let sep = b + argv[b..].iter().position(|a| a == "--").unwrap();
            let mut out = Vec::new();
            let mut index = b + 1;
            while index < sep {
                if argv[index] == "--die-with-parent" {
                    index += 1;
                } else if argv[index] == "--ro-bind"
                    && argv
                        .get(index + 2)
                        .is_some_and(|path| path == "/run/thegn-lead")
                {
                    index += 3;
                } else {
                    out.push(argv[index].clone());
                    index += 1;
                }
            }
            out
        };
        assert_eq!(mounts(&tab.argv), mounts(&wake.argv));
        assert!(
            wake.env
                .iter()
                .any(|(k, v)| k == "THEGN_CALLER" && v == "lead:wake/t1")
        );
    }

    #[test]
    fn headless_spec_never_puts_the_prompt_in_argv_unquoted() {
        let fx = fixture();
        for prompt in [
            "hi $(touch pwned) `id` ; rm -rf ~",
            "it's '; touch pwned; echo '",
            "line1\nline2 && reboot",
        ] {
            let launch = headless(&fx, prompt, true).unwrap();
            let cmd = inner_command(&launch.spec);
            let quoted = thegn_core::util::sh_quote(prompt);
            assert!(cmd.contains(&quoted), "{cmd}");
            // The only occurrence of the raw text is inside its quoting.
            let without = cmd.replacen(&quoted, "", 1);
            assert!(!without.contains("touch pwned"), "{cmd}");
            assert!(!without.contains("reboot"), "{cmd}");
            assert!(
                launch
                    .spec
                    .argv
                    .iter()
                    .all(|a| !a.contains("pwned") || *a == cmd),
                "the prompt reaches only the single inner shell command"
            );
        }
    }

    #[test]
    fn headless_spec_carries_a_prompt_file_under_the_notes_dir() {
        let mut fx = fixture();
        set_agent(
            &mut fx,
            "name = \"lead-agent\"\ncommand = \"true {prompt_file}\"",
        );
        let launch = headless(&fx, "secret prompt", true).unwrap();
        let file = launch.prompt_file().expect("prompt file").to_path_buf();
        assert!(
            file.starts_with(fx.root.join("notes")),
            "{}",
            file.display()
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "secret prompt");
        let cmd = inner_command(&launch.spec);
        assert!(!cmd.contains("secret prompt"), "{cmd}");
        assert!(cmd.contains(&thegn_core::util::sh_quote(&file.to_string_lossy())));
        drop(launch);
        assert!(!file.exists(), "the prompt file is removed with the launch");
    }

    #[test]
    fn headless_spec_gives_pi_a_private_writable_home() {
        let mut fx = fixture();
        set_agent(&mut fx, "name = \"lead-agent\"\ncommand = \"pi\"");
        let launch = headless(&fx, "hi", true).unwrap();
        let home = fx.root.join("state/thegn/lead-harness/pi");
        let home_s = home.display().to_string();
        assert!(home.is_dir());
        assert!(
            launch
                .spec
                .env
                .iter()
                .any(|(k, v)| k == "PI_CODING_AGENT_DIR" && *v == home_s),
            "{:?}",
            launch.spec.env
        );
        assert!(has(&launch.spec.argv, &["--bind", &home_s, &home_s]));
        // The interactive tab gets the same private home.
        let tab = run(&fx, true, vec![], vec![]).unwrap();
        assert!(has(&tab.argv, &["--bind", &home_s, &home_s]));
    }

    fn has(argv: &[String], needle: &[&str]) -> bool {
        argv.windows(needle.len())
            .any(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
    }

    #[test]
    fn launch_spec_without_lead_config_bails() {
        let mut fx = fixture();
        fx.cfg.lead = None;
        let err = run(&fx, true, vec![], vec![]).unwrap_err();
        assert!(err.to_string().contains("[lead]"), "{err}");
    }

    #[test]
    fn launch_spec_without_bwrap_bails_and_never_returns_a_host_argv() {
        let fx = fixture();
        let err = run(&fx, false, vec![], vec![]).unwrap_err();
        assert_eq!(err.to_string(), NO_BWRAP);
        assert!(
            !fx.root.join("notes").exists(),
            "a refused launch creates nothing"
        );
    }

    #[test]
    fn launch_spec_refuses_environment_prefixed_programs() {
        let mut fx = fixture();
        fx.cfg.agents =
            vec![toml::from_str("name = \"lead-agent\"\ncommand = \"FOO=1 claude\"").unwrap()];

        let error = run(&fx, true, vec![], vec![]).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("must not start with an environment assignment"),
            "{error}"
        );
    }

    #[test]
    fn seatbelt_launch_default_omits_keychain_specific_denies() {
        let mut fx = fixture();
        let program = fx.root.join("lead-agent");
        std::fs::write(&program, "fixture executable").unwrap();
        fx.program = Some(program);

        let launch = run_mode_backend(
            &fx,
            LeadMode::Interactive {
                group: "lead",
                tab: 0,
            },
            Ok(SandboxBackend::Seatbelt),
            vec![],
            vec![],
        )
        .unwrap();
        let profile = launch
            .spec
            .argv
            .iter()
            .find(|arg| arg.contains("(allow default"))
            .unwrap();

        assert!(!profile.contains("com.apple.SecurityServer"));
        assert!(!profile.contains("com.apple.securityd"));
        assert!(!profile.contains("Library/Keychains"));
    }

    #[test]
    fn seatbelt_launch_uses_host_proxy_and_absolute_agent_program() {
        let mut fx = fixture();
        fx.cfg.lead.as_mut().unwrap().macos_keychain = false;
        let state = fx.root.join("state");
        std::fs::remove_dir(&state).unwrap();
        let canonical_state = fx.root.join("resolved-state");
        std::fs::create_dir_all(&canonical_state).unwrap();
        if crate::platform::symlink_dir_for_test(&canonical_state, &state).is_err() {
            return;
        }
        let program_path = fx.root.join("bin dir/lead-agent");
        std::fs::create_dir_all(program_path.parent().unwrap()).unwrap();
        std::fs::write(&program_path, "fixture executable").unwrap();
        fx.program = Some(program_path.clone());
        fx.cfg.agents = vec![
            toml::from_str(&format!(
                "name = \"lead-agent\"\ncommand = '\"{}\" --flag'\n",
                program_path.display()
            ))
            .unwrap(),
        ];
        let launch = run_mode_backend(
            &fx,
            LeadMode::Interactive {
                group: "lead",
                tab: 0,
            },
            Ok(SandboxBackend::Seatbelt),
            vec![],
            vec![],
        )
        .unwrap();
        let spec = launch.spec;
        assert_eq!(spec.backend, "sandbox-exec");
        assert!(!spec.argv.iter().any(|arg| arg == "bwrap"));
        assert_eq!(
            spec.argv
                .iter()
                .filter(|arg| *arg == "__lead-netbridge")
                .count(),
            1
        );
        assert!(spec.argv.iter().any(|arg| arg == "--direct-proxy"));
        assert!(spec.argv.iter().any(|arg| arg == "/usr/bin/sandbox-exec"));
        let profile = spec
            .argv
            .iter()
            .find(|arg| arg.contains("(allow default"))
            .unwrap();
        assert!(profile.contains("localhost:4242"));
        assert!(!profile.contains("localhost:*"));
        assert_eq!(profile.matches("(allow network-outbound").count(), 2);
        assert!(profile.contains("(deny network*\n)"));
        assert!(profile.contains("com.apple.dnssd.service"));
        assert!(profile.contains("com.apple.SecurityServer"));
        assert!(profile.contains("com.apple.securityd"));
        assert!(profile.contains("Library/Keychains"));
        assert!(profile.contains("mDNSResponder"));
        let temp_dir = spec
            .env
            .iter()
            .find(|(key, _)| key == "TMPDIR")
            .map(|(_, value)| PathBuf::from(value))
            .unwrap();
        assert!(profile.contains(temp_dir.to_str().unwrap()));
        assert!(profile.contains(canonical_prospective(&temp_dir).to_str().unwrap()));
        let agent = std::fs::canonicalize(fx.program.unwrap())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(spec.argv.iter().any(|arg| arg == &agent));
        let proxy = spec
            .env
            .iter()
            .rev()
            .find(|(key, _)| key == "HTTP_PROXY")
            .map(|(_, value)| value)
            .unwrap();
        assert!(proxy.starts_with("http://127.0.0.1:"));
        for key in [
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            assert!(
                spec.env
                    .iter()
                    .rev()
                    .any(|(env_key, value)| env_key == key && value == proxy)
            );
        }
        assert!(
            spec.env
                .iter()
                .rev()
                .any(|(key, value)| { key == "NO_PROXY" && value == "127.0.0.1,localhost" })
        );
        assert!(
            spec.env
                .iter()
                .rev()
                .any(|(key, value)| { key == "no_proxy" && value == "127.0.0.1,localhost" })
        );
        assert!(
            spec.env
                .iter()
                .any(|(key, value)| key == "TMPDIR" && value.ends_with("/tmp"))
        );
    }

    #[test]
    fn launch_spec_wraps_the_agent_in_a_read_only_bwrap() {
        let fx = fixture();
        let sock_dir = fx.root.join("run-sock");
        let state_run = fx.root.join("state-run");
        std::fs::create_dir_all(&sock_dir).unwrap();
        let spec = run(
            &fx,
            true,
            vec![fx.root.join("repo")],
            vec![sock_dir.clone(), state_run.clone()],
        )
        .unwrap();
        let notes = fx.root.join("notes");
        let notes_s = notes.display().to_string();
        let sock_s = sock_dir.display().to_string();
        let run_s = state_run.display().to_string();
        assert_eq!(spec.backend, "bwrap");
        assert_eq!(spec.cwd.as_deref(), Some(notes.as_path()));
        assert!(!spec.remote && !spec.degraded);
        assert!(has(&spec.argv, &["--ro-bind", "/", "/"]), "{:?}", spec.argv);
        assert!(has(&spec.argv, &["--bind", &notes_s, &notes_s]));
        assert!(has(&spec.argv, &["--tmpfs", &sock_s]), "{:?}", spec.argv);
        assert!(
            state_run.is_dir(),
            "a missing control dir is created to be masked"
        );
        assert!(has(&spec.argv, &["--tmpfs", &run_s]));
        assert!(has(&spec.argv, &["--chdir", &notes_s]));
        assert!(
            spec.argv
                .windows(3)
                .any(|args| args[0] == "--ro-bind" && args[2] == "/run/thegn-lead")
        );
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            assert!(has(&spec.argv, &["--setenv", key, "http://127.0.0.1:3128"]));
        }
        for key in ["NO_PROXY", "no_proxy"] {
            assert!(has(&spec.argv, &["--setenv", key, "127.0.0.1,localhost"]));
        }
        assert!(has(&spec.argv, &["--control-target", "127.0.0.1:4242"]));
        assert!(
            spec.env
                .iter()
                .any(|(key, value)| { key == "THEGN_CONTROL_ADDR" && value == "127.0.0.1:4242" })
        );
        assert!(
            spec.argv
                .iter()
                .position(|arg| arg == "bwrap")
                .is_some_and(|bwrap| {
                    spec.argv[bwrap..]
                        .windows(3)
                        .any(|args| args[0] == "--" && args[2] == "__lead-netbridge")
                })
        );
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            assert!(
                spec.env
                    .iter()
                    .any(|(name, value)| name == key && value == "http://127.0.0.1:3128")
            );
        }
        assert!(
            spec.env
                .iter()
                .any(|(name, value)| name == "NO_PROXY" && value == "127.0.0.1,localhost")
        );
        assert!(
            !spec.argv.iter().any(|a| a == "--die-with-parent"),
            "a daemon-owned pane drops --die-with-parent like the terminal path"
        );
        let bwrap = spec.argv.iter().position(|a| a == "bwrap").expect("bwrap");
        let sep = bwrap + spec.argv[bwrap..].iter().position(|a| a == "--").unwrap();
        assert!(bwrap < sep && spec.argv[sep + 1..].iter().any(|a| a.contains("true")));
        assert!(
            spec.env
                .iter()
                .any(|(k, v)| k == "THEGN_CALLER" && v == "lead:lead/0")
        );
    }

    #[test]
    fn launch_spec_refuses_a_notes_dir_inside_a_repo_without_creating_it() {
        let mut fx = fixture();
        let repo = fx.root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        if let Some(lead) = fx.cfg.lead.as_mut() {
            lead.notes_dir = Some(repo.join("notes"));
        }
        let err = run(&fx, true, vec![repo.clone()], vec![]).unwrap_err();
        assert!(err.to_string().contains("notes_dir"), "{err}");
        assert!(!repo.join("notes").exists());
    }

    #[test]
    fn launch_spec_refuses_a_notes_dir_symlinked_into_a_repo() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let mut fx = fixture();
        let repo = fx.root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let link = fx.root.join("link");
        crate::platform::test_symlink(&repo, &link).unwrap();
        if let Some(lead) = fx.cfg.lead.as_mut() {
            lead.notes_dir = Some(link.join("notes"));
        }
        assert!(run(&fx, true, vec![repo.clone()], vec![]).is_err());
        assert!(!repo.join("notes").exists());
    }

    #[test]
    fn launch_spec_refuses_a_notes_dir_inside_a_masked_control_dir() {
        let mut fx = fixture();
        let control = fx.root.join("control");
        std::fs::create_dir_all(&control).unwrap();
        if let Some(lead) = fx.cfg.lead.as_mut() {
            lead.notes_dir = Some(control.join("notes"));
        }
        assert!(run(&fx, true, vec![], vec![control]).is_err());
    }

    #[test]
    fn readable_under_a_mask_must_be_a_regular_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let mask = root.join("run");
        std::fs::create_dir_all(mask.join("sub")).unwrap();
        std::fs::write(mask.join("token"), "t").unwrap();
        let outside = root.join("elsewhere");
        let got = readable_under_masks(
            &[mask.join("token"), outside],
            std::slice::from_ref(&mask),
            &[],
        )
        .unwrap();
        assert_eq!(got, vec![mask.join("token")]);
        // A directory under a mask re-exposes only the regular files
        // directly inside it that `keep` names, never its subdirectories
        // and never another file (another Lead's token).
        std::fs::write(mask.join("sub/mcp.json"), "{}").unwrap();
        std::fs::write(mask.join("sub/other.json"), "{}").unwrap();
        std::fs::create_dir_all(mask.join("sub/nested")).unwrap();
        assert_eq!(
            readable_under_masks(
                &[mask.join("sub")],
                std::slice::from_ref(&mask),
                &["mcp.json"]
            )
            .unwrap(),
            vec![mask.join("sub/mcp.json")]
        );
        assert!(
            readable_under_masks(&[mask.join("sub")], std::slice::from_ref(&mask), &[])
                .unwrap()
                .is_empty(),
            "a file not in `keep` is never re-exposed"
        );
        if crate::platform::test_symlink_supported() {
            crate::platform::test_symlink(&mask.join("token"), &mask.join("link")).unwrap();
            assert!(readable_under_masks(&[mask.join("link")], &[mask], &[]).is_ok());
        }
    }

    #[test]
    fn isolated_launch_uses_the_native_network_bridge_without_an_external_tool() {
        let mut fx = fixture();
        isolated(&mut fx);
        let spec = run(&fx, true, vec![], vec![]).unwrap();
        assert!(spec.argv.iter().any(|arg| arg == "--unshare-net"));
        assert!(!spec.argv.iter().any(|arg| arg == "pasta"));
    }

    #[test]
    fn isolated_without_a_listener_address_bails() {
        let mut fx = fixture();
        isolated(&mut fx);
        fx.listener = None;
        assert!(run(&fx, true, vec![], vec![]).is_err());
    }

    #[test]
    fn isolated_runs_bwrap_in_a_private_network_namespace() {
        let mut fx = fixture();
        isolated(&mut fx);
        let spec = run(&fx, true, vec![], vec![]).unwrap();
        let bwrap = spec.argv.iter().position(|a| a == "bwrap").expect("bwrap");
        assert!(spec.argv.iter().any(|arg| arg == "--unshare-net"));
        let separator = spec.argv[bwrap..]
            .iter()
            .position(|arg| arg == "--")
            .map(|offset| bwrap + offset)
            .expect("bwrap command separator");
        assert!(bwrap < separator);
        assert_eq!(spec.argv[separator + 2], "__lead-netbridge");
        assert!(!spec.argv.iter().any(|arg| arg == "pasta"));
        assert!(!spec.argv.iter().any(|a| a == "--map-host-loopback"));
        assert_eq!(spec.backend, "bwrap");
        assert!(has(&spec.argv, &["--cap-drop", "ALL"]), "{:?}", spec.argv);
        // The headless spec follows the same path.
        let wake = headless(&fx, "go", true).unwrap().spec;
        assert!(wake.argv.iter().any(|arg| arg == "--unshare-net"));
        assert!(!wake.argv.iter().any(|arg| arg == "pasta"));
        assert!(wake.argv.iter().any(|arg| arg == "__lead-netbridge"));
        assert!(
            wake.env
                .iter()
                .any(|(key, value)| { key == "https_proxy" && value == "http://127.0.0.1:3128" })
        );
    }

    #[test]
    fn shared_host_network_is_refused_before_creating_sandbox_state() {
        let mut fx = fixture();
        if let Some(lead) = fx.cfg.lead.as_mut() {
            lead.network = LeadNetwork::Host;
        }
        let err = run(&fx, true, vec![], vec![]).unwrap_err();
        assert_eq!(err.to_string(), HOST_NETWORK_REFUSED);
        assert!(!fx.root.join("notes").exists());
    }

    #[test]
    fn the_state_dir_is_masked_and_the_notes_dir_bound_after_it() {
        let mut fx = fixture();
        let state = fx.root.join("state/thegn");
        let notes = state.join("lead");
        if let Some(lead) = fx.cfg.lead.as_mut() {
            lead.notes_dir = Some(notes.clone());
        }
        std::fs::create_dir_all(fx.root.join("data/thegn")).unwrap();
        let spec = run(&fx, true, vec![], vec![]).unwrap();
        let state_s = state.display().to_string();
        let notes_s = notes.display().to_string();
        let data_s = fx.root.join("data/thegn").display().to_string();
        let pos = |needle: &[&str]| {
            spec.argv
                .windows(needle.len())
                .position(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
                .unwrap_or_else(|| panic!("{needle:?} not in {:?}", spec.argv))
        };
        let mask = pos(&["--tmpfs", &state_s]);
        pos(&["--tmpfs", &data_s]);
        let bind = pos(&["--bind", &notes_s, &notes_s]);
        assert!(mask < bind, "the notes dir is re-exposed after the mask");
        assert!(
            has(
                &spec.argv,
                &[
                    "--tmpfs",
                    &fx.root.join("cache/thegn").display().to_string()
                ]
            ),
            "a missing thegn dir is created and masked"
        );
        assert!(fx.root.join("cache/thegn").is_dir());
        assert!(
            !fx.root
                .join("home")
                .join(thegn_core::migrate_brand::LEGACY_HOME_DIR_NAME)
                .exists(),
            "a missing legacy dir is neither created nor masked"
        );
    }

    #[test]
    fn dev_instance_state_is_masked_while_repo_and_lead_home_remain_exposed() {
        let mut fx = fixture();
        set_agent(
            &mut fx,
            "name = \"lead-agent\"\ncommand = \"claude\"\nharness = \"claude\"",
        );
        let dev_state = fx.root.join("home/.thegn-devel/state/thegn");
        let dev_home = fx.root.join("home/.thegn-devel/home");
        std::fs::create_dir_all(dev_state.join("logs")).unwrap();
        std::fs::create_dir_all(&dev_home).unwrap();
        std::fs::write(dev_state.join("thegn.db"), "database sentinel").unwrap();
        std::fs::write(dev_state.join("logs/thegn.log"), "log sentinel").unwrap();
        std::fs::create_dir_all(dev_state.join("sessions/scrollback")).unwrap();
        std::fs::write(
            dev_state.join("sessions/scrollback/worker.txt"),
            "scrollback sentinel",
        )
        .unwrap();
        // A registered repo can live beneath the dev instance's masked
        // THEGN_DIR; the allowlisted read-only bind must come after the mask.
        let repo = dev_home.join("worktrees/repo");
        std::fs::create_dir_all(&repo).unwrap();

        let spec = run(&fx, true, vec![repo.clone()], vec![]).unwrap();
        let dev_state_s = dev_state.display().to_string();
        let repo_s = repo.display().to_string();
        let notes_s = fx.root.join("notes").display().to_string();
        let private_home_s = fx
            .root
            .join("state/thegn/lead-harness/claude")
            .display()
            .to_string();
        let pos = |needle: &[&str]| {
            spec.argv
                .windows(needle.len())
                .position(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
                .unwrap_or_else(|| panic!("{needle:?} not in {:?}", spec.argv))
        };
        assert!(has(&spec.argv, &["--tmpfs", &dev_state_s]));
        let dev_home_s = dev_home.display().to_string();
        assert!(has(&spec.argv, &["--tmpfs", &dev_home_s]));
        for secret in [
            dev_state.join("thegn.db"),
            dev_state.join("logs/thegn.log"),
            dev_state.join("sessions/scrollback/worker.txt"),
        ] {
            let secret = secret.display().to_string();
            assert!(
                !has(&spec.argv, &["--ro-bind", &secret, &secret]),
                "masked state file was re-exposed: {secret}"
            );
        }
        let dev_home_mask = pos(&["--tmpfs", &dev_home_s]);
        let repo_rebind = pos(&["--ro-bind", &repo_s, &repo_s]);
        assert!(
            dev_home_mask < repo_rebind,
            "approved repo is rebound after its home mask"
        );
        assert!(
            !spec
                .argv
                .windows(2)
                .any(|w| w[0] == "--bind" && w[1] == repo_s),
            "an approved repo remains read-only"
        );
        assert!(has(&spec.argv, &["--bind", &notes_s, &notes_s]));
        assert!(has(
            &spec.argv,
            &["--bind", &private_home_s, &private_home_s]
        ));
    }

    #[test]
    fn the_thegn_home_is_masked_and_repos_beneath_it_come_back_read_only() {
        let fx = fixture();
        let thegn_home = fx.root.join("thegn-home");
        std::fs::create_dir_all(thegn_home.join("ssh")).unwrap();
        let repo = thegn_home.join("worktrees/r");
        std::fs::create_dir_all(&repo).unwrap();
        let spec = run(&fx, true, vec![repo.clone()], vec![]).unwrap();
        let home_s = thegn_home.display().to_string();
        let repo_s = repo.display().to_string();
        let pos = |needle: &[&str]| {
            spec.argv
                .windows(needle.len())
                .position(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
                .unwrap_or_else(|| panic!("{needle:?} not in {:?}", spec.argv))
        };
        let mask = pos(&["--tmpfs", &home_s]);
        let ro = pos(&["--ro-bind", &repo_s, &repo_s]);
        assert!(mask < ro, "the repo is re-exposed after the mask");
        assert!(
            !spec
                .argv
                .windows(2)
                .any(|w| w[0] == "--bind" && w[1] == repo_s),
            "a repo is never writable"
        );
    }

    /// A config dir beneath a repo beneath a state mask must stay masked
    /// after the repo's read-only re-bind; otherwise backups and signing keys
    /// in it leak through the repo grant.
    #[test]
    fn a_config_dir_nested_under_a_reexposed_repo_stays_masked_after_the_rebind() {
        let mut fx = fixture();
        let thegn_home = fx.root.join("thegn-home");
        let repo = thegn_home.join("repos/r");
        let config_dir = repo.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("config.toml"), "").unwrap();
        fx.config_path = config_dir.join("config.toml");
        let spec = run(&fx, true, vec![repo.clone()], vec![]).unwrap();
        let thegn_home_s = thegn_home.display().to_string();
        let repo_s = repo.display().to_string();
        let config_s = config_dir.display().to_string();
        let pos = |needle: &[&str]| {
            spec.argv
                .windows(needle.len())
                .position(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
                .unwrap_or_else(|| panic!("{needle:?} not in {:?}", spec.argv))
        };
        let mask = pos(&["--tmpfs", &thegn_home_s]);
        let ro = pos(&["--ro-bind", &repo_s, &repo_s]);
        let remask = pos(&["--tmpfs", &config_s]);
        assert!(
            mask < ro,
            "the repo is re-exposed after the outer state mask"
        );
        assert!(
            ro < remask,
            "the nested config dir is masked again after the repo re-bind"
        );
    }

    #[test]
    fn the_config_dir_is_masked_with_only_config_toml_and_file_secrets_hidden() {
        let mut fx = fixture();
        let config_dir = fx.root.join("config/thegn");
        std::fs::create_dir_all(config_dir.join("nix-signing")).unwrap();
        std::fs::write(config_dir.join("config.toml"), "").unwrap();
        let secret = fx.root.join("sec/tok");
        std::fs::create_dir_all(secret.parent().unwrap()).unwrap();
        std::fs::write(&secret, "lin_x").unwrap();
        fx.cfg.issues.issue_accounts = vec![
            toml::from_str(&format!(
                "name = \"a\"\nprovider = \"linear\"\ntoken = \"file:{}\"",
                secret.display()
            ))
            .unwrap(),
        ];
        let spec = run(&fx, true, vec![], vec![]).unwrap();
        let dir_s = config_dir.display().to_string();
        let file_s = config_dir.join("config.toml").display().to_string();
        let secret_s = secret.display().to_string();
        assert!(
            has(&spec.argv, &["--ro-bind", "/dev/null", &secret_s]),
            "{:?}",
            spec.argv
        );
        let pos = |needle: &[&str]| {
            spec.argv
                .windows(needle.len())
                .position(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
                .unwrap_or_else(|| panic!("{needle:?} not in {:?}", spec.argv))
        };
        let mask = pos(&["--tmpfs", &dir_s]);
        let file = pos(&["--ro-bind", &file_s, &file_s]);
        assert!(mask < file, "config.toml is re-exposed after the mask");
    }

    #[test]
    fn push_and_inbox_secrets_are_unset_or_hidden() {
        let mut fx = fixture();
        let inbox = fx.root.join("sec/inbox");
        std::fs::create_dir_all(inbox.parent().unwrap()).unwrap();
        std::fs::write(&inbox, "k").unwrap();
        let push = &mut fx.cfg.notifications.push;
        push.token = "env:NTFY_TOKEN".into();
        push.inbox.inbox_secret = format!("file:{}", inbox.display());
        push.sinks = vec![thegn_core::config_push::PushSinkConfig {
            token: "env:SINK_TOKEN".into(),
            ..Default::default()
        }];
        let spec = run(&fx, true, vec![], vec![]).unwrap();
        assert!(
            has(&spec.argv, &["--unsetenv", "NTFY_TOKEN"]),
            "{:?}",
            spec.argv
        );
        assert!(has(&spec.argv, &["--unsetenv", "SINK_TOKEN"]));
        let inbox_s = inbox.display().to_string();
        assert!(has(&spec.argv, &["--ro-bind", "/dev/null", &inbox_s]));
    }

    #[test]
    fn harness_homes_are_masked_while_the_private_home_is_bound() {
        let mut fx = fixture();
        set_agent(&mut fx, "name = \"lead-agent\"\ncommand = \"pi\"");
        let home = fx.root.join("home");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".pi")).unwrap();
        std::fs::write(home.join(".claude.json"), "{}").unwrap();
        let spec = run(&fx, true, vec![], vec![]).unwrap();
        let s = |p: PathBuf| p.display().to_string();
        let claude = s(home.join(".claude"));
        let pi = s(home.join(".pi"));
        let claude_json = s(home.join(".claude.json"));
        let private = s(fx.root.join("state/thegn/lead-harness/pi"));
        let state = s(fx.root.join("state/thegn"));
        assert!(has(&spec.argv, &["--tmpfs", &claude]), "{:?}", spec.argv);
        assert!(has(&spec.argv, &["--tmpfs", &pi]));
        assert!(has(&spec.argv, &["--tmpfs", &state]));
        assert!(has(&spec.argv, &["--ro-bind", "/dev/null", &claude_json]));
        let mask = spec
            .argv
            .windows(2)
            .position(|w| w[0] == "--tmpfs" && w[1] == state)
            .unwrap();
        let bind = spec
            .argv
            .windows(3)
            .position(|w| w[0] == "--bind" && w[1] == private && w[2] == private)
            .expect("private harness home bound");
        assert!(mask < bind);
        assert!(
            !spec
                .argv
                .windows(2)
                .any(|w| w[0] == "--bind" && (w[1] == claude || w[1] == pi)),
            "the shared harness homes are never writable"
        );
    }

    #[test]
    fn launch_unsets_the_display() {
        let fx = fixture();
        let spec = run(&fx, true, vec![], vec![]).unwrap();
        for k in ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"] {
            assert!(has(&spec.argv, &["--unsetenv", k]), "{k}");
        }
    }

    #[test]
    fn prepare_mask_dir_skips_tmp_and_refuses_a_file() {
        assert_eq!(prepare_mask_dir(Path::new("/tmp/thegn-x")).unwrap(), None);
        assert_eq!(prepare_mask_dir(Path::new("rel")).unwrap(), None);
        // outside /tmp: the Lead's private /tmp swallows masks there
        let tmp = tempfile::Builder::new()
            .prefix(".lead-launch-test-")
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .unwrap();
        let file = tmp.path().join("f");
        std::fs::write(&file, "").unwrap();
        assert!(prepare_mask_dir(&file).is_err());
    }

    /// The fixture's mask set, without a launch.
    fn fixture_masks(fx: &Fixture, control: Vec<PathBuf>) -> MaskSet {
        fixture_masks_for_platform(fx, control, std::env::consts::OS)
    }

    fn fixture_masks_for_platform(fx: &Fixture, control: Vec<PathBuf>, platform: &str) -> MaskSet {
        fixture_masks_with_account(fx, control, platform, None)
    }

    fn fixture_masks_with_account(
        fx: &Fixture,
        control: Vec<PathBuf>,
        platform: &str,
        account_home: Option<PathBuf>,
    ) -> MaskSet {
        let no = || Err(anyhow::anyhow!(NO_BWRAP));
        let roots = || -> anyhow::Result<Vec<PathBuf>> { Ok(Vec::new()) };
        let dirs = move |_: &Config| control.clone();
        let mcp =
            |_: &Config, _: &Path, _: &str| -> anyhow::Result<crate::lead::mcp::LeadMcpPlan> {
                panic!("the mask set mints nothing")
            };
        let none = |_: &str, _: &Path| -> Option<PathBuf> { None };
        let no_exe = || -> Option<PathBuf> { None };
        mask_set_for_platform(
            &LeadHost {
                sandbox_backend: &no,
                repo_roots: &roots,
                control_dirs: &dirs,
                mcp: &mcp,
                revoke_mcp: &no_revoke_mcp,
                daemon_owned: false,
                state_home: fx.root.join("state"),
                data_home: fx.root.join("data"),
                cache_home: fx.root.join("cache"),
                home: Some(fx.root.join("home")),
                account_home,
                thegn_dir: fx.root.join("thegn-home"),
                config_path: fx.config_path.clone(),
                agent_program: &none,
                current_exe: &no_exe,
            },
            &fx.cfg,
            platform,
        )
        .unwrap()
    }

    #[test]
    fn mask_set_hides_the_cloud_and_password_store_credentials_a_standard_pane_hides() {
        let fx = fixture();
        let home = fx.root.join("home");
        for dir in [
            ".aws",
            ".kube",
            ".config/gcloud",
            ".password-store",
            ".gnupg",
        ] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        std::fs::create_dir_all(home.join(".docker")).unwrap();
        std::fs::write(home.join(".docker/config.json"), "{\"auths\":{}}").unwrap();
        std::fs::write(home.join(".vault-token"), "s.x").unwrap();
        std::fs::write(home.join(".gnupg/secring.gpg"), "k").unwrap();
        let masks = fixture_masks(&fx, Vec::new());
        for dir in [
            ".aws",
            ".kube",
            ".config/gcloud",
            ".password-store",
            ".gnupg",
        ] {
            assert!(masks.dirs.contains(&home.join(dir)), "{dir}: {masks:?}");
        }
        for file in [".docker/config.json", ".vault-token"] {
            assert!(masks.files.contains(&home.join(file)), "{file}: {masks:?}");
        }
        // A file beneath an already masked dir needs no bind of its own.
        assert!(
            !masks.files.contains(&home.join(".gnupg/secring.gpg")),
            "{masks:?}"
        );
        // Every standard credential path that exists is a mask root.
        let roots = masks.roots();
        for rel in thegn_core::sandbox_hidden::STANDARD_CREDENTIAL_PATHS {
            let path = home.join(rel);
            if std::fs::symlink_metadata(&path).is_ok() {
                assert!(
                    roots.iter().any(|root| path.starts_with(root)),
                    "{rel}: {roots:?}"
                );
            }
        }
    }

    #[test]
    fn a_symlinked_credential_file_is_hidden_at_its_target() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let fx = fixture();
        let home = fx.root.join("home");
        std::fs::create_dir_all(home.join(".gnupg")).unwrap();
        let target = home.join(".local/share/private-key.gpg");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "key").unwrap();
        crate::platform::test_symlink(&target, &home.join(".gnupg/secring.gpg")).unwrap();
        let masks = fixture_masks(&fx, Vec::new());
        assert!(masks.dirs.contains(&home.join(".gnupg")), "{masks:?}");
        assert!(masks.files.contains(&target), "{masks:?}");
        let spec = run(&fx, true, vec![], vec![]).unwrap();
        let target_s = target.display().to_string();
        assert!(
            has(&spec.argv, &["--ro-bind", "/dev/null", &target_s]),
            "{:?}",
            spec.argv
        );
    }

    #[test]
    fn a_credential_dir_inside_a_reexposed_repo_is_refused() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let fx = fixture();
        let thegn_home = fx.root.join("thegn-home");
        let repo = thegn_home.join("worktrees/r");
        let credentials = repo.join("aws");
        std::fs::create_dir_all(&credentials).unwrap();
        std::fs::write(credentials.join("credentials"), "[default]\n").unwrap();
        crate::platform::test_symlink(&credentials, &fx.root.join("home/.aws")).unwrap();
        let err = run(&fx, true, vec![repo], vec![]).unwrap_err().to_string();
        assert!(err.contains("cannot re-expose the repo"), "{err}");
    }

    #[test]
    fn a_tilde_file_secret_is_hidden_at_the_account_home_too() {
        let mut fx = fixture();
        let account = fx.root.join("account");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::write(account.join(".linear-token"), "lin_x").unwrap();
        fx.cfg.issues.issue_accounts = vec![
            toml::from_str("name = \"a\"\nprovider = \"linear\"\ntoken = \"file:~/.linear-token\"")
                .unwrap(),
        ];
        // `$HOME` (the fixture's `home`) has no such file: the resolver reads
        // it from the account home, so that copy must read as empty.
        let masks = fixture_masks_with_account(
            &fx,
            Vec::new(),
            std::env::consts::OS,
            Some(account.clone()),
        );
        assert!(
            masks.files.contains(&account.join(".linear-token")),
            "{masks:?}"
        );
    }

    #[test]
    fn macos_masks_temp_paths_that_linux_bwrap_handles_with_its_private_mount() {
        let fx = fixture();
        let linux = fixture_masks_for_platform(&fx, vec![PathBuf::from("/tmp")], "linux");
        let macos = fixture_masks_for_platform(&fx, vec![PathBuf::from("/tmp")], "macos");
        assert!(!linux.dirs.contains(&PathBuf::from("/tmp")));
        assert!(macos.dirs.contains(&PathBuf::from("/tmp")));
    }

    #[test]
    fn mask_set_covers_state_data_cache_thegn_dir_harness_homes_and_credentials() {
        let fx = fixture();
        let home = fx.root.join("home");
        for dir in [
            "state/thegn",
            "data/thegn",
            "cache/thegn",
            "thegn-home",
            "home/.claude",
            "home/.ssh",
            "home/.mcp-auth",
            "run-sock",
        ] {
            std::fs::create_dir_all(fx.root.join(dir)).unwrap();
        }
        std::fs::write(home.join(".netrc"), "machine x").unwrap();
        std::fs::write(home.join(".npmrc"), "//registry/:_authToken=x").unwrap();
        let masks = fixture_masks(&fx, vec![fx.root.join("run-sock")]);
        for dir in [
            "state/thegn",
            "data/thegn",
            "cache/thegn",
            "thegn-home",
            "home/.claude",
        ] {
            assert!(
                masks.state_dirs.contains(&fx.root.join(dir)),
                "{dir}: {masks:?}"
            );
        }
        assert!(masks.dirs.contains(&home.join(".ssh")), "{masks:?}");
        assert!(masks.dirs.contains(&fx.root.join("run-sock")));
        assert!(masks.files.contains(&home.join(".netrc")));
        assert!(masks.dirs.contains(&home.join(".mcp-auth")), "{masks:?}");
        assert!(masks.files.contains(&home.join(".npmrc")), "{masks:?}");
        let roots = masks.roots();
        for p in [
            home.join(".ssh"),
            home.join(".netrc"),
            fx.root.join("thegn-home"),
        ] {
            assert!(roots.contains(&p), "{}", p.display());
        }
        // Read-only: a missing mount point is neither created nor listed.
        assert!(!home.join(".codex").exists());
        assert!(!roots.contains(&home.join(".codex")));
    }

    #[test]
    fn mask_set_keeps_a_nested_state_mask_under_an_outer_state_mask() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let fx = fixture();
        let outer = fx.root.join("thegn-home");
        let nested = outer.join("claude");
        std::fs::create_dir_all(&nested).unwrap();
        crate::platform::test_symlink(&nested, &fx.root.join("home/.claude")).unwrap();
        let masks = fixture_masks(&fx, vec![]);
        assert!(masks.state_dirs.contains(&outer), "{masks:?}");
        assert!(masks.state_dirs.contains(&nested), "{masks:?}");
    }

    #[test]
    fn launch_refuses_an_agent_binary_under_the_masked_claude_home() {
        let mut fx = fixture();
        let local = fx.root.join("home/.claude/local");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("claude"), "").unwrap();
        fx.program = Some(local.join("claude"));
        let err = run(&fx, true, vec![], vec![]).unwrap_err().to_string();
        assert!(err.starts_with("the Lead's agent binary "), "{err}");
        assert!(
            err.contains(&format!(
                "is under {}, which the Lead sandbox hides",
                fx.root.join("home/.claude").display()
            )),
            "{err}"
        );
        assert!(err.contains("~/.local/bin"), "{err}");
    }

    #[test]
    fn bwrap_checks_a_quoted_program_word_even_when_later_args_expand() {
        let mut fx = fixture();
        let local = fx.root.join("home/.claude/local");
        std::fs::create_dir_all(&local).unwrap();
        let program = local.join("claude");
        std::fs::write(&program, "").unwrap();
        let command = format!("'{}' --add-dir \"$HOME/notes\"", program.display());
        fx.cfg.agents[0].command = command;
        fx.program = Some(program.clone());
        fx.program_word = Some(program.to_string_lossy().into_owned());

        let err = run(&fx, true, vec![], vec![]).unwrap_err().to_string();

        assert!(err.starts_with("the Lead's agent binary "), "{err}");
        assert!(err.contains(&program.display().to_string()), "{err}");
    }

    #[test]
    fn launch_refuses_a_thegn_executable_under_the_masked_thegn_home() {
        let mut fx = fixture();
        let bin = fx.root.join("thegn-home/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("thegn"), "").unwrap();
        fx.exe = Some(bin.join("thegn"));
        let err = run(&fx, true, vec![], vec![]).unwrap_err().to_string();
        assert!(err.starts_with("the Lead's thegn executable "), "{err}");
        assert!(
            err.contains(&fx.root.join("thegn-home").display().to_string()),
            "{err}"
        );
        // A thegn built inside a registered worktree beneath the mask comes
        // back read-only: allowed.
        let repo = fx.root.join("thegn-home/worktrees/r");
        let built = repo.join("target/debug");
        std::fs::create_dir_all(&built).unwrap();
        std::fs::write(built.join("thegn"), "").unwrap();
        fx.exe = Some(built.join("thegn"));
        assert!(run(&fx, true, vec![repo], vec![]).is_ok());
        // Anything outside the masks is fine.
        let elsewhere = fx.root.join("bin");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("thegn"), "").unwrap();
        fx.exe = Some(elsewhere.join("thegn"));
        fx.program = Some(elsewhere.join("thegn"));
        assert!(run(&fx, true, vec![], vec![]).is_ok());
    }

    #[test]
    fn the_private_mcp_dir_is_writable_and_its_env_is_set() {
        let fx = fixture();
        let spec = run(&fx, true, vec![], vec![]).unwrap();
        let dir = fx.root.join("state/thegn/lead-harness/mcp");
        assert!(dir.is_dir());
        let dir_s = dir.display().to_string();
        assert!(
            has(&spec.argv, &["--bind", &dir_s, &dir_s]),
            "{:?}",
            spec.argv
        );
        let env = |k: &str| {
            spec.env
                .iter()
                .rev()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(env("THEGN_LEAD_MCP_HOME"), Some(dir_s.clone()));
        for (k, sub) in [
            ("npm_config_cache", "npm"),
            ("UV_CACHE_DIR", "uv"),
            ("BUN_INSTALL_CACHE_DIR", "bun"),
            ("MCP_REMOTE_CONFIG_DIR", "mcp-auth"),
        ] {
            assert_eq!(env(k), Some(dir.join(sub).display().to_string()), "{k}");
        }
        assert_eq!(mcp_dir_env(&dir).len(), 5);
    }

    #[test]
    fn harness_home_env_matches_the_launch_and_the_login() {
        for command in ["claude", "pi"] {
            let mut fx = fixture();
            set_agent(
                &mut fx,
                &format!("name = \"lead-agent\"\ncommand = \"{command}\""),
            );
            let state = fx.root.join("state");
            let (var, dir) = harness_home_env(&fx.cfg, &state).expect(command);
            let spec = run(&fx, true, vec![], vec![]).unwrap();
            let dir_s = dir.display().to_string();
            assert!(
                spec.env.iter().any(|(k, v)| *k == var && *v == dir_s),
                "{command}: {:?}",
                spec.env
            );
        }
    }

    #[test]
    fn canonical_prospective_resolves_the_existing_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        assert_eq!(
            canonical_prospective(&root.join("a/b")),
            root.join("a").join("b")
        );
    }
}
