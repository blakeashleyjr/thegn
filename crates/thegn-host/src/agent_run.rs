//! Running a headless CLI agent to completion, off the event loop.
//!
//! The single place thegn spawns a fixing agent. Background queues decide *that*
//! an agent should run and *what* to tell it ([`thegn_core::agent_task`] renders
//! the prompt and resolves the command); this module owns the process mechanics,
//! which are the same regardless of what is being fixed:
//!
//! * cwd is the work's **own worktree** — never the canonical checkout;
//! * a login shell, so an npm-global `claude` is on PATH;
//! * its own process group/job, so completion is defined over the agent's whole
//!   tree and the deadline reaps it (`bounded`, unix only);
//! * stdout/stderr are drained on the calling thread by `thegn_proc`'s poll
//!   reader (a chatty agent must not deadlock or SIGPIPE on a full pipe), with
//!   only a bounded tail retained — this runs off the compositor;
//! * the inherited git environment scrubbed, so the agent's `git` operates on
//!   its cwd rather than an inherited `GIT_DIR`/`GIT_INDEX_FILE`.
//!
//! Keeping it in one module is what stops a second queue from re-deriving the
//! quoting contract and re-stubbing the Windows path.

use thegn_core::agent_task::{TaskKind, TaskVars};
use thegn_core::store::WorkspaceStore;

#[cfg(test)]
thread_local! {
    static FORCE_HEADLESS_UNSUPPORTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Explain why the shared runner cannot execute on this platform. Callers use
/// this before changing queue state or spending an attempt.
pub(crate) fn headless_unsupported() -> Option<String> {
    #[cfg(test)]
    if FORCE_HEADLESS_UNSUPPORTED.with(std::cell::Cell::get) {
        return Some("headless agent handoff is not supported on this platform (THE-235); held, no attempt spent".into());
    }
    #[cfg(not(unix))]
    {
        return Some("headless agent handoff is not supported on this platform (THE-235); held, no attempt spent".into());
    }
    #[cfg(unix)]
    None
}

/// Shared capability report for every task kind admitted by this runner.
pub(crate) fn headless_capability() -> thegn_core::agent_task::HeadlessCapability {
    thegn_core::agent_task::HeadlessCapability::new(headless_unsupported())
}

#[cfg(test)]
pub(crate) fn force_headless_unsupported() -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            FORCE_HEADLESS_UNSUPPORTED.with(|value| value.set(false));
        }
    }
    FORCE_HEADLESS_UNSUPPORTED.with(|value| value.set(true));
    Reset
}

/// Name configured headless agent settings that cannot run on this platform.
/// These are advisory because the queues hold the work for a human instead.
pub(crate) fn headless_settings_warnings(cfg: &thegn_core::config::Config) -> Vec<String> {
    let Some(reason) = headless_unsupported() else {
        return Vec::new();
    };

    let mut warnings = Vec::new();
    for (section, agent, agent_command, enabled) in [
        (
            "[merge_queue]",
            cfg.merge_queue.agent.trim(),
            cfg.merge_queue.agent_command.trim(),
            true,
        ),
        (
            "[pr_queue]",
            cfg.pr_queue.agent.trim(),
            cfg.pr_queue.agent_command.trim(),
            true,
        ),
        (
            "[autopilot]",
            cfg.autopilot.agent.trim(),
            cfg.autopilot.agent_command.trim(),
            cfg.autopilot.enabled,
        ),
    ] {
        let mut configured = Vec::new();
        if enabled && !agent.is_empty() {
            configured.push("agent");
        }
        if enabled && !agent_command.is_empty() {
            configured.push("agent_command");
        }
        if !configured.is_empty() {
            warnings.push(format!(
                "{section} agent settings are configured, but {reason}: the queue holds work for a human instead of running the agent (configured keys: {})",
                configured.join(", ")
            ));
        }
    }

    // Workspace overlays can turn a queue on while inheriting its command
    // from the global configuration. Diagnose the resulting effective values.
    for (slug, workspace) in &cfg.workspace {
        let mut merge_queue = cfg.merge_queue.clone();
        workspace.merge_queue.clone().apply(&mut merge_queue);
        let mut pr_queue = cfg.pr_queue.clone();
        workspace.pr_queue.clone().apply(&mut pr_queue);
        let mut autopilot = cfg.autopilot.clone();
        workspace.autopilot.clone().apply(&mut autopilot);

        for (section, agent, agent_command, enabled) in [
            (
                format!("[workspace.{slug}.merge_queue]"),
                merge_queue.agent.trim(),
                merge_queue.agent_command.trim(),
                true,
            ),
            (
                format!("[workspace.{slug}.pr_queue]"),
                pr_queue.agent.trim(),
                pr_queue.agent_command.trim(),
                true,
            ),
            (
                format!("[workspace.{slug}.autopilot]"),
                autopilot.agent.trim(),
                autopilot.agent_command.trim(),
                autopilot.enabled,
            ),
        ] {
            let mut configured = Vec::new();
            if enabled && !agent.is_empty() {
                configured.push("agent");
            }
            if enabled && !agent_command.is_empty() {
                configured.push("agent_command");
            }
            if !configured.is_empty() {
                warnings.push(format!(
                    "{section} agent settings are configured, but {reason}: the queue holds work for a human instead of running the agent (effective keys: {})",
                    configured.join(", ")
                ));
            }
        }
    }
    warnings
}

/// Ceiling for any rendered agent command, queue or daemon launch.
pub(crate) const MAX_RENDERED_COMMAND_BYTES: usize = 100 * 1024;

/// Ceiling for an agent's task payload (the prompt itself), checked before any
/// rendering or prompt-file write. A `{prompt}` launch is already bounded by
/// `MAX_RENDERED_COMMAND_BYTES`; this bounds the `{prompt_file}` transport,
/// which carries the prompt outside argv and had no ceiling of its own.
pub(crate) const MAX_AGENT_PAYLOAD_BYTES: usize = 1024 * 1024;

/// Refuse a task prompt over [`MAX_AGENT_PAYLOAD_BYTES`], naming both sizes.
pub(crate) fn check_agent_payload(prompt: &str) -> Result<(), String> {
    if prompt.len() > MAX_AGENT_PAYLOAD_BYTES {
        return Err(format!(
            "agent task prompt is {} bytes, over the {} byte payload limit: shorten the task prompt",
            prompt.len(),
            MAX_AGENT_PAYLOAD_BYTES
        ));
    }
    Ok(())
}

/// The refusal for a `{prompt_file}` launch whose placement is not local.
pub(crate) const PROMPT_FILE_REMOTE_REFUSAL: &str =
    "{prompt_file} needs a local sandbox: the prompt file cannot reach a remote placement";

#[cfg(any(unix, test))]
fn rendered_command_exceeds_limit(command: &str) -> bool {
    command.len() > MAX_RENDERED_COMMAND_BYTES
}

#[cfg(any(unix, test))]
fn fit_command(
    template: &str,
    prompt: &str,
    vars: &TaskVars,
) -> Result<Option<(String, usize)>, thegn_core::agent_task::TemplateError> {
    let command = thegn_core::agent_task::substitute_command(template, prompt, vars)?;
    if !rendered_command_exceeds_limit(&command) {
        return Ok(Some((command, prompt.len())));
    }
    if !template.contains("{prompt}") {
        return Ok(None);
    }

    let mut prompt_bytes = prompt.len() / 2;
    loop {
        let bounded_prompt = thegn_core::agent_task::bound_text(prompt, prompt_bytes);
        let command = thegn_core::agent_task::substitute_command(template, &bounded_prompt, vars)?;
        if !rendered_command_exceeds_limit(&command) {
            return Ok(Some((command, bounded_prompt.len())));
        }
        if prompt_bytes == 0 {
            return Ok(None);
        }
        prompt_bytes /= 2;
    }
}

pub(crate) fn uses_prompt_file(template: &str) -> bool {
    thegn_core::agent_task::template_vars(template)
        .is_ok_and(|vars| vars.iter().any(|name| name == "prompt_file"))
}

#[cfg(unix)]
pub(crate) fn prompt_file_dir(
    worktree: &str,
    sandbox: Option<&thegn_core::sandbox::SandboxSpec>,
) -> Result<thegn_core::fsperm::PrivateDir, String> {
    if sandbox.is_some_and(|spec| !spec.placement.is_local()) {
        return Err(PROMPT_FILE_REMOTE_REFUSAL.into());
    }
    let worktree = std::path::Path::new(worktree);
    let git_dir = thegn_core::git_memo::git_dir(worktree).ok_or_else(|| {
        "{prompt_file}: the worktree has no git dir to hold the prompt file".to_string()
    })?;
    let directory = thegn_core::fsperm::ensure_private_dir_beneath(
        &git_dir,
        std::path::Path::new("thegn-task"),
    )
    .map_err(|error| {
        format!(
            "{{prompt_file}}: {}: {error}",
            git_dir.join("thegn-task").display()
        )
    })?;
    let removed = sweep_stale_prompt_files(
        &directory,
        std::time::SystemTime::now(),
        bounded::MAX_TIMEOUT,
    );
    if removed > 0 {
        tracing::info!(
            target: "thegn::agent",
            removed,
            "removed stale prompt files left by an interrupted run"
        );
    }
    Ok(directory)
}

/// An owner-only prompt file, removed on drop. Whoever holds it (a queue run,
/// or a daemon session for its whole life) owns the file's lifetime.
///
/// While held it keeps a shared advisory lock on the file, so the age sweep in
/// any process (`sweep_stale_prompt_files`) leaves a live file alone however
/// old it is. The lock dies with the holder, so a crash-left file is swept.
#[cfg(unix)]
#[derive(Debug)]
pub(crate) struct PromptFile {
    directory: Option<thegn_core::fsperm::PrivateDir>,
    name: Option<String>,
    path: std::path::PathBuf,
    /// The open handle carrying the shared lock.
    _lease: std::fs::File,
}

#[cfg(unix)]
impl PromptFile {
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }
}

#[cfg(unix)]
impl Drop for PromptFile {
    fn drop(&mut self) {
        let (Some(directory), Some(name)) = (self.directory.take(), self.name.take()) else {
            return;
        };
        let remove = move || {
            if let Err(error) = directory.remove_file(&name) {
                tracing::debug!(%error, "unable to remove prompt file");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(remove)),
            Err(_) => remove(),
        }
    }
}

/// Non-unix hosts cannot hold a prompt file: the type is uninhabited so the
/// daemon path compiles and `write_session_prompt_file` refuses instead.
#[cfg(not(unix))]
#[derive(Debug)]
pub(crate) struct PromptFile {
    never: std::convert::Infallible,
}

#[cfg(not(unix))]
impl PromptFile {
    pub(crate) fn path(&self) -> &std::path::Path {
        match self.never {}
    }
}

/// Write `prompt` to an owner-only prompt file under the local worktree's git
/// dir for a daemon-owned session. The caller has already checked that the
/// worktree's placement is local. The caller hands the returned file to the
/// session it launches, which removes it when the session ends; a refused
/// launch drops it, so nothing is left behind.
#[cfg(unix)]
pub(crate) fn write_session_prompt_file(
    worktree: &str,
    prompt: &str,
) -> Result<PromptFile, String> {
    check_agent_payload(prompt)?;
    let directory = prompt_file_dir(worktree, None)?;
    write_prompt_file(directory, prompt)
}

#[cfg(not(unix))]
pub(crate) fn write_session_prompt_file(
    _worktree: &str,
    _prompt: &str,
) -> Result<PromptFile, String> {
    Err(
        "{prompt_file} needs a unix host: this platform cannot hold an owner-only prompt file"
            .into(),
    )
}

/// Sweep crash-left lease-managed prompt files older than `bounded::MAX_TIMEOUT`,
/// the longest permitted agent deadline. Only regular `prompt-lease-*` files
/// are touched; legacy `prompt-*` files remain untouched because an old daemon
/// may still own one. Links and other names are left alone, and so is a file
/// whose `PromptFile` is still held (its shared lock refuses the sweep's
/// exclusive one). This runs in the agent worker, off the UI loop.
#[cfg(unix)]
pub(crate) fn sweep_stale_prompt_files(
    directory: &thegn_core::fsperm::PrivateDir,
    now: std::time::SystemTime,
    max_age: std::time::Duration,
) -> usize {
    let names = match directory.file_names() {
        Ok(names) => names,
        Err(error) => {
            // best-effort: a listing failure must not block an agent dispatch.
            tracing::debug!(
                target: "thegn::agent",
                %error,
                "unable to list prompt files for stale-file sweep"
            );
            return 0;
        }
    };
    let mut removed = 0;
    for entry in names {
        let Some(name) = entry.to_str() else {
            continue;
        };
        // Before leases existed, daemon sessions wrote `prompt-*` names and
        // held no lock. An old daemon can still own one during an upgrade, so
        // only the lease-managed namespace is eligible for cleanup.
        if !name.starts_with("prompt-lease-") {
            continue;
        }
        let result = (|| {
            let file = directory.open_regular_nofollow_read_write(name)?;
            let modified = file.metadata()?.modified()?;
            if !now.duration_since(modified).is_ok_and(|age| age >= max_age) {
                return Ok(false);
            }
            match lock_prompt_exclusive(&file) {
                // No holder: crash-left. The lock is released when `file` drops.
                Ok(()) => directory.remove_file(name),
                // A live holder (a running session) still owns it.
                Err(std::fs::TryLockError::WouldBlock) => Ok(false),
                // An inconclusive probe is never authority to unlink.
                Err(std::fs::TryLockError::Error(error)) => Err(error),
            }
        })();
        match result {
            Ok(true) => removed += 1,
            Ok(false) => {}
            Err(error) => {
                // best-effort: an invalid or changing entry must not block dispatch.
                tracing::debug!(
                    target: "thegn::agent",
                    name,
                    %error,
                    "unable to inspect stale prompt-file candidate"
                );
            }
        }
    }
    removed
}

#[cfg(unix)]
pub(crate) fn write_prompt_file(
    directory: thegn_core::fsperm::PrivateDir,
    prompt: &str,
) -> Result<PromptFile, String> {
    let (name, path) = directory
        .create_owner_only_temp_with_prefix("prompt-lease-", prompt.as_bytes())
        .map_err(|error| {
            format!(
                "{{prompt_file}}: create prompt file in {}: {error}",
                directory.path().display()
            )
        })?;
    // The lease: a separate open file description with a shared lock, so the
    // sweep's exclusive `try_lock` on its own handle fails while this lives,
    // even in the same process.
    let lease = directory
        .open_regular_nofollow(&name)
        .and_then(lock_prompt_shared);
    let lease = match lease {
        Ok(file) => file,
        Err(error) => {
            if let Err(cleanup_error) = directory.remove_file(&name) {
                tracing::debug!(target: "thegn::agent", %cleanup_error, "unable to remove prompt file after lease failure");
            }
            return Err(format!(
                "{{prompt_file}}: unable to protect prompt file: {error}"
            ));
        }
    };
    Ok(PromptFile {
        directory: Some(directory),
        name: Some(name),
        path,
        _lease: lease,
    })
}

/// One dispatch: where to run, what to say, and how long to allow.
#[cfg_attr(
    not(unix),
    allow(
        dead_code,
        reason = "The Windows stub only reads kind; THE-235 uses these fields on Unix."
    )
)]
pub(crate) struct AgentTaskRun<'a> {
    pub kind: TaskKind,
    /// Absolute path of the worktree the agent works in (its cwd).
    pub worktree: &'a str,
    /// The rendered prompt — prose, handed over through one configured channel.
    pub prompt: &'a str,
    /// The command template, already resolved (`agent_command`, or an
    /// `[[agents]]` entry's headless form). Placeholders are bare.
    pub command_template: &'a str,
    /// Variables the command template may reference, minus runner-supplied
    /// `{prompt}` and `{prompt_file}`.
    pub vars: &'a TaskVars,
    /// Deadline for this invocation, in seconds. 0 is not "unbounded": it maps
    /// to a finite ceiling ([`bounded::AGENT_CEILING`]).
    pub timeout_secs: u64,
    /// When `Some`, run the agent command INSIDE this resolved sandbox. `None`
    /// is reserved for an explicit, audited host opt-out. The floor decision
    /// itself is made by `agent_floor_gate` before this run — a fail-closed
    /// miss never reaches here.
    pub sandbox: Option<thegn_core::sandbox::SandboxSpec>,
    /// Run with a credential-free environment. Every autonomous handoff
    /// (autopilot and queue agents) must not inherit the launcher's credentials.
    /// Interactive panes do not use this runner.
    pub credential_free: bool,
}

/// How the autonomous worker floor resolves for one dispatch — the attribution
/// split. A fail-closed miss (or an unbuildable sandbox under a demanded floor)
/// is [`InfraHold`](AgentDispatch::InfraHold): the queue entry is held, never the
/// branch/PR marked failed (the merge-guard doctrine). A runnable spec is also
/// provisioned and preflighted before this gate returns; VPN-requiring specs are
/// held until queued dispatch can attach their tunnel.
pub(crate) enum AgentDispatch {
    /// Run the task; `Some(spec)` runs it inside that sandbox, `None` on the host.
    Run(Option<thegn_core::sandbox::SandboxSpec>),
    /// Run, but the floor was missed under `degrade` — carry the warning to log.
    RunDegraded(Option<thegn_core::sandbox::SandboxSpec>, String),
    /// Do not run: an infrastructure failure. Hold the entry; never blame the code.
    InfraHold(String),
}

/// What happened when a headless agent was dispatched.
#[cfg_attr(
    not(unix),
    allow(
        dead_code,
        reason = "the Windows stub only reports NotStarted (THE-235)"
    )
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AgentRunVerdict {
    /// The agent ran to an exit; `None` means it was killed by a signal.
    Exited(Option<i32>),
    /// The agent ran but was cut short (timeout, cancellation, unsettled group, or reap failure).
    /// It consumed its attempt.
    Interrupted(String),
    /// No agent process ever did any work. This infrastructure failure must not consume an attempt.
    NotStarted(String),
}

impl AgentRunVerdict {
    pub(crate) fn exited_zero(&self) -> bool {
        matches!(self, Self::Exited(Some(0)))
    }

    pub(crate) fn not_started(&self) -> Option<&str> {
        match self {
            Self::NotStarted(reason) => Some(reason),
            Self::Exited(_) | Self::Interrupted(_) => None,
        }
    }

    fn is_infrastructure(&self) -> bool {
        matches!(self, Self::Interrupted(_) | Self::NotStarted(_))
    }
}

/// Give each queue agent a distinct role-bound OCI name derived from its exact
/// worktree path, so it cannot collide with the main sandbox or another queue agent.
fn scope_agent_spec(
    mut spec: thegn_core::sandbox::SandboxSpec,
    worktree: &str,
) -> thegn_core::sandbox::SandboxSpec {
    spec.name = thegn_core::sandbox::container_name_for_path_with_profile(
        std::path::Path::new(worktree),
        Some("queue-agent"),
    );
    credential_free_spec(spec)
}

const AGENT_GIT_CONFIG: [(&str, &str); 10] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_SYSTEM", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_COUNT", "3"),
    ("GIT_CONFIG_KEY_0", "credential.helper"),
    ("GIT_CONFIG_VALUE_0", ""),
    ("GIT_CONFIG_KEY_1", "gc.auto"),
    ("GIT_CONFIG_VALUE_1", "0"),
    ("GIT_CONFIG_KEY_2", "maintenance.auto"),
    ("GIT_CONFIG_VALUE_2", "false"),
];

// These are harmless commit metadata, not credentials. The resolver validates
// them from the repository's effective Git identity because a sealed HOME
// cannot read the host's global gitconfig.
const AUTONOMOUS_ENV_BLOCK: [&str; 51] = [
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GPG_AGENT_INFO",
    "GNUPGHOME",
    "GPG_TTY",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GITLAB_TOKEN",
    "GL_TOKEN",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "NPM_TOKEN",
    "NODE_AUTH_TOKEN",
    "VAULT_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_CONFIG_FILE",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "AZURE_ACCESS_TOKEN",
    "AZURE_CLIENT_SECRET",
    "AZURE_CONFIG_DIR",
    "GH_CONFIG_DIR",
    "DOCKER_CONFIG",
    "DOCKER_AUTH_CONFIG",
    "KUBECONFIG",
    "NETRC",
    "CARGO_NETRC",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "DBUS_SYSTEM_BUS_ADDRESS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "ftp_proxy",
    "THEGN_CONTROL_SOCKET",
    "THEGN_DAEMON_SOCKET",
    "THEGN_STATE_DIR",
    "THEGN_RUNTIME_DIR",
];

/// Remove credential-bearing mounts and environment from an autonomous agent's
/// resolved sandbox. Interactive pane specs do not pass through this helper.
pub(crate) fn credential_free_spec(
    spec: thegn_core::sandbox::SandboxSpec,
) -> thegn_core::sandbox::SandboxSpec {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    credential_free_spec_at(spec, home.as_deref())
}

fn credential_free_spec_at(
    mut spec: thegn_core::sandbox::SandboxSpec,
    home: Option<&std::path::Path>,
) -> thegn_core::sandbox::SandboxSpec {
    spec.env = credential_free_env(spec.env);
    spec.env_overrides.clear();
    for (key, value) in AGENT_GIT_CONFIG {
        spec.env.retain(|(existing, _)| existing != key);
        spec.env.push((key.to_string(), value.to_string()));
    }
    for key in AUTONOMOUS_ENV_BLOCK {
        if !spec.env_block.iter().any(|blocked| blocked == key) {
            spec.env_block.push(key.to_string());
        }
    }
    if let Some(home) = home {
        let identity_dests = thegn_core::ssh_creds::identity_mounts_at(home, &[])
            .into_iter()
            .map(|mount| mount.dest)
            .collect::<Vec<_>>();
        strip_credential_mounts(&mut spec.mounts, home, &identity_dests);
    }
    spec
}

fn strip_credential_mounts(
    mounts: &mut Vec<thegn_core::sandbox::Mount>,
    home: &std::path::Path,
    identity_dests: &[String],
) {
    let credential_dirs = [
        home.join(".ssh"),
        home.join(".gnupg"),
        home.join(".config/gh"),
        home.join(".config/git"),
        home.join(".config/gcloud"),
        home.join(".aws"),
        home.join(".azure"),
        home.join(".docker"),
        home.join(".kube"),
        home.join(".netrc"),
        home.join(".npmrc"),
    ];
    mounts.retain(|mount| {
        let dest = std::path::Path::new(&mount.dest);
        !identity_dests.contains(&mount.dest)
            && !credential_dirs
                .iter()
                .any(|credential_dir| dest.starts_with(credential_dir))
    });
}

/// Provision a resolved dispatch target before a queue can claim its work.
/// VPN attachment is not yet supported for queued agents, so a requested VPN
/// fails closed instead of entering a sandbox without its required network.
pub(crate) fn provision_dispatch(
    dispatch: AgentDispatch,
    provision: &dyn Fn(&thegn_core::sandbox::SandboxSpec) -> Result<Option<String>, String>,
) -> AgentDispatch {
    let (spec, degraded_warning) = match dispatch {
        AgentDispatch::Run(None) => return AgentDispatch::Run(None),
        AgentDispatch::RunDegraded(None, warning) => {
            return AgentDispatch::RunDegraded(None, warning);
        }
        AgentDispatch::InfraHold(reason) => return AgentDispatch::InfraHold(reason),
        AgentDispatch::Run(Some(spec)) => (spec, None),
        AgentDispatch::RunDegraded(Some(spec), warning) => (spec, Some(warning)),
    };

    if spec.vpn.is_some() {
        return AgentDispatch::InfraHold(format!(
            "sandbox `{}` requests a VPN, which queued agent dispatch cannot attach yet (THE-304); held",
            spec.name
        ));
    }
    let provisioning_warning = match provision(&spec) {
        Ok(warning) => warning,
        Err(error) => {
            return AgentDispatch::InfraHold(format!(
                "agent sandbox `{}` could not be provisioned: {error}",
                spec.name
            ));
        }
    };
    match (degraded_warning, provisioning_warning) {
        (Some(warning), Some(provisioning_warning)) => {
            AgentDispatch::RunDegraded(Some(spec), format!("{warning}; {provisioning_warning}"))
        }
        (Some(warning), None) => AgentDispatch::RunDegraded(Some(spec), warning),
        (None, Some(warning)) => AgentDispatch::RunDegraded(Some(spec), warning),
        (None, None) => AgentDispatch::Run(Some(spec)),
    }
}

/// Apply a resolver-specific refusal after floor admission but before a
/// dispatch can provision its sandbox or run a preflight.
pub(crate) fn check_dispatch_before_provision(
    dispatch: AgentDispatch,
    check: impl FnOnce(&thegn_core::sandbox::SandboxSpec) -> Option<String>,
) -> AgentDispatch {
    match dispatch {
        AgentDispatch::Run(Some(spec)) => match check(&spec) {
            Some(reason) => AgentDispatch::InfraHold(reason),
            None => AgentDispatch::Run(Some(spec)),
        },
        AgentDispatch::RunDegraded(Some(spec), warning) => match check(&spec) {
            Some(reason) => AgentDispatch::InfraHold(reason),
            None => AgentDispatch::RunDegraded(Some(spec), warning),
        },
        other => other,
    }
}

/// The git common dir to require writable for a queue agent, including when it
/// is nested under the main checkout's writable worktree mount.
fn queue_git_common_dir(worktree: &std::path::Path) -> Option<std::path::PathBuf> {
    let common = thegn_core::util::git_common_dir(worktree);
    let common = std::fs::canonicalize(&common).unwrap_or(common);
    Some(common)
}

/// Why a queue agent must be held because its composed sandbox cannot write
/// the worktree or Git metadata, if so.
fn queue_worker_hold(
    spec: &thegn_core::sandbox::SandboxSpec,
    git_common_dir: Option<&std::path::Path>,
) -> Option<String> {
    use thegn_core::sandbox_worker_ready::{
        CallbackBinary, WorkerFacts, classify_worker, launch_hold_reason,
    };

    if !spec.placement.is_local() {
        return None;
    }
    let readiness = classify_worker(&WorkerFacts {
        linux_host: cfg!(target_os = "linux"),
        backend: spec.backend,
        mounts: &spec.mounts,
        worktree: &spec.worktree,
        git_common_dir,
        callback: CallbackBinary::Present,
        provider_home: None,
        provider_home_exists: true,
    });
    launch_hold_reason(readiness).map(|reason| {
        format!(
            "queue agent held: stage-worker readiness `{}` for {} (backend `{}`): {reason}; fix the sandbox mounts (see `thegn doctor`); the branch was not marked failed",
            readiness.as_str(),
            spec.worktree.display(),
            spec.backend.label()
        )
    })
}

/// Turn a runnable sandboxed dispatch into an infrastructure hold when its
/// composed sandbox cannot write. Host dispatches and existing holds pass through.
fn hold_unready_worker(dispatch: AgentDispatch) -> AgentDispatch {
    let hold = match &dispatch {
        AgentDispatch::Run(Some(spec)) | AgentDispatch::RunDegraded(Some(spec), _) => {
            let common = queue_git_common_dir(&spec.worktree);
            queue_worker_hold(spec, common.as_deref())
        }
        AgentDispatch::Run(None)
        | AgentDispatch::RunDegraded(None, _)
        | AgentDispatch::InfraHold(_) => None,
    };
    match hold {
        Some(reason) => AgentDispatch::InfraHold(reason),
        None => dispatch,
    }
}

fn compose_unverified_warning(
    spec: &thegn_core::sandbox::SandboxSpec,
    report: &thegn_core::sandbox_compose::EnsureReport,
) -> Option<String> {
    report.compose_unverified.as_ref().map(|reason| {
        format!(
            "sandbox {}: Compose config could not be inspected ({reason}); protected host binds were not checked; isolation reported as {}",
            spec.backend.label(),
            thegn_core::sandbox_compose::compose_reported_isolation(
                spec.capabilities().isolation,
                report
            )
            .as_str()
        )
    })
}

/// Resolve a queue agent task's sandbox + floor into a dispatch decision. With
/// the sandbox opt-out, the `[sandbox]` floor still applies: fail-closed floors
/// hold, explicit degrade labels the dispatch, and an explicit off/host choice
/// runs only as a credential-free, audited degraded host path.
/// With the opt-in on, the worktree's sandbox is resolved and its honest class
/// compared against at least the `[sandbox]` floor in force (default:
/// shared-kernel, refusing on a miss), via the pure
/// [`thegn_core::sandbox_floor::queue_agent_gate`]. The queue floor can raise
/// that boundary but cannot weaken it.
/// Before returning a runnable dispatch, this gate ensures the sandbox and
/// proves it can execute a noninteractive preflight command.
pub(crate) fn agent_floor_gate(
    full: &thegn_core::config::Config,
    worktree: &str,
    sandbox_on: bool,
    floor: thegn_core::config::IsolationFloor,
    on_miss: thegn_core::config::OnFloorMiss,
) -> AgentDispatch {
    if !sandbox_on {
        return agent_floor_gate_with_profile(
            full,
            worktree,
            false,
            floor,
            on_miss,
            Some(thegn_core::config::SandboxProfile::Sealed),
        );
    }
    let effective = effective_queue_fixer_sandbox(full, worktree).map(|sandbox| {
        require_sandbox_profile(sandbox, Some(thegn_core::config::SandboxProfile::Sealed))
    });
    agent_floor_gate_with_effective_check(full, worktree, floor, on_miss, effective, |_| None)
}

/// Resolve a queue agent dispatch using the caller's already-open state DB.
/// CI log ingestion uses this so its fixture and dispatch gate share a private
/// database without changing process-global state paths.
pub(crate) fn agent_floor_gate_with_db(
    full: &thegn_core::config::Config,
    db: &thegn_core::db::Db,
    worktree: &str,
    sandbox_on: bool,
    floor: thegn_core::config::IsolationFloor,
    on_miss: thegn_core::config::OnFloorMiss,
) -> AgentDispatch {
    if !sandbox_on {
        return match effective_uncontained_agent_sandbox_with_db(full, worktree, db) {
            Ok((effective, profile_known)) => {
                uncontained_agent_gate(&effective, Some(worktree), profile_known)
            }
            Err(reason) => AgentDispatch::InfraHold(reason),
        };
    }
    let effective = effective_queue_fixer_sandbox_with_db(full, worktree, db).map(|sandbox| {
        require_sandbox_profile(sandbox, Some(thegn_core::config::SandboxProfile::Sealed))
    });
    agent_floor_gate_with_effective_check_and_db(
        full,
        db,
        worktree,
        floor,
        on_miss,
        effective,
        |_| None,
    )
}

/// Resolve a queued agent sandbox while requiring a particular profile. Used
/// by merge gates, whose isolation policy is independent of the worktree's
/// ordinary sandbox profile.
pub(crate) fn agent_floor_gate_with_profile(
    full: &thegn_core::config::Config,
    worktree: &str,
    sandbox_on: bool,
    floor: thegn_core::config::IsolationFloor,
    on_miss: thegn_core::config::OnFloorMiss,
    required_profile: Option<thegn_core::config::SandboxProfile>,
) -> AgentDispatch {
    agent_floor_gate_with_profile_check(
        full,
        worktree,
        sandbox_on,
        floor,
        on_miss,
        required_profile,
        |_| None,
    )
}

/// Resolve a queued sandbox and run `check` after its isolation floor passes,
/// but before provisioning or preflight. Merge gates use this to reject
/// backends they cannot safely use before those backends can create resources.
pub(crate) fn agent_floor_gate_with_profile_check(
    full: &thegn_core::config::Config,
    worktree: &str,
    sandbox_on: bool,
    floor: thegn_core::config::IsolationFloor,
    on_miss: thegn_core::config::OnFloorMiss,
    required_profile: Option<thegn_core::config::SandboxProfile>,
    check: impl FnOnce(&thegn_core::sandbox::SandboxSpec) -> Option<String>,
) -> AgentDispatch {
    if !sandbox_on {
        let (effective, profile_known) = match effective_uncontained_agent_sandbox(full, worktree) {
            Ok(effective) => effective,
            Err(reason) => return AgentDispatch::InfraHold(reason),
        };
        return uncontained_agent_gate(&effective, Some(worktree), profile_known);
    }
    let effective = effective_agent_sandbox(full, worktree)
        .map(|effective| require_sandbox_profile(effective, required_profile));
    agent_floor_gate_with_effective_check(full, worktree, floor, on_miss, effective, check)
}

fn require_sandbox_profile(
    mut sandbox: thegn_core::config::SandboxConfig,
    required_profile: Option<thegn_core::config::SandboxProfile>,
) -> thegn_core::config::SandboxConfig {
    if let Some(profile) = required_profile {
        sandbox.profile = profile;
    }
    sandbox
}

/// Resolve the sandbox an uncontained (`agent_sandbox = false`) queue agent
/// would run under. Returns the effective `SandboxConfig` plus whether its
/// profile is KNOWN for this worktree: `true` after a full local resolve
/// (env overlay + zone), and `true` when the worktree has a pin — but
/// `false` on the early returns (worktree path unresolved, repo root missing,
/// remote or unresolved env), where the profile is only the global default
/// under an applied pin. A sealed hold must not fire on that guess.
fn effective_uncontained_agent_sandbox(
    full: &thegn_core::config::Config,
    worktree: &str,
) -> Result<(thegn_core::config::SandboxConfig, bool), String> {
    let db = thegn_core::db::Db::open()
        .map_err(|error| format!("could not read the worktree isolation pin: {error:#}"))?;
    effective_uncontained_agent_sandbox_with_db(full, worktree, &db)
}

fn effective_uncontained_agent_sandbox_with_db(
    full: &thegn_core::config::Config,
    worktree: &str,
    db: &thegn_core::db::Db,
) -> Result<(thegn_core::config::SandboxConfig, bool), String> {
    let selection = db
        .worktree_sandbox_profile(worktree)
        .map_err(|error| format!("could not read the worktree isolation pin: {error:#}"))?;
    let mut sandbox = full.sandbox.clone();
    if let Some(profile) = selection {
        sandbox.profile = profile;
    }
    // Past this point the profile is this worktree's pin (or the global
    // default when unpinned) — nothing local has been resolved for it.
    let pin_known = selection.as_ref().is_some();
    let Some(worktree_path) = std::path::Path::new(worktree).canonicalize().ok() else {
        return Ok((sandbox, pin_known));
    };
    let Some(repo_root) = crate::merge_ops::repo_root_of(&worktree_path) else {
        return Ok((sandbox, pin_known));
    };
    let location = thegn_core::remote::GitLoc::Local(worktree_path.clone());
    let selected = db
        .effective_env_selection(
            &worktree_path.to_string_lossy(),
            &repo_root.to_string_lossy(),
        )
        .map_err(|error| format!("could not read the worktree environment selection: {error:#}"))?;
    let environment = full.resolve_env(&repo_root, &location, &worktree_path, &selected);
    if !full.zone.is_empty() {
        use thegn_core::store::ZoneStore as _;
        db.zone_of_worktree(&worktree_path.to_string_lossy())
            .map_err(|error| {
                format!(
                    "thegn cannot read the zone membership of {}: {error:#}; refusing the agent without its zone policy",
                    worktree_path.display()
                )
            })?;
    }
    if environment.unresolved_selection || environment.is_remote() {
        return Ok((sandbox, pin_known));
    }
    let mut environment = environment;
    crate::handlers::repo_trust::apply_zone(
        db,
        full,
        &worktree_path.to_string_lossy(),
        &mut environment,
    )
    .map_err(|error| format!("{error:#}; refusing the agent without its zone policy"))?;
    sandbox.profile = environment.sandbox.profile;
    Ok((sandbox, true))
}

/// The uncontained dispatch decision. `profile_known` is whether the
/// effective profile was resolved for THIS worktree (its pin, or a full local
/// resolve) rather than falling back to the global default because the
/// worktree path, repo root or env could not be resolved. The sealed hold
/// fires only for a known profile: an unpinned global sealed profile with an
/// unresolvable worktree follows main's floor behaviour (off/degrade runs) —
/// only a PINNED sealed worktree refuses.
fn uncontained_agent_gate(
    sb: &thegn_core::config::SandboxConfig,
    worktree: Option<&str>,
    profile_known: bool,
) -> AgentDispatch {
    use thegn_core::config::OnFloorMiss;

    let floor = thegn_core::sandbox_floor::floor_in_force(sb, false);
    if profile_known && sb.profile.hides_home() {
        return AgentDispatch::InfraHold(format!(
            "sealed worktree cannot run its queue agent on the host; {}",
            thegn_core::sandbox_floor::standard_switch_hint(worktree)
        ));
    }
    if floor.required_rank().is_none() {
        return AgentDispatch::RunDegraded(
            None,
            "queue agent running credential-free on the host because the trusted operator explicitly opted out of sandbox isolation (agent_sandbox = false or isolation_floor = \"off\")".into(),
        );
    }
    match thegn_core::sandbox_floor::miss_policy_in_force(sb) {
        OnFloorMiss::Fail => AgentDispatch::InfraHold(format!(
            "queue agent held: agent_sandbox = false would run it on the host, but the [sandbox] \
             isolation floor in force is `{}` and refuses a miss — set the queue's \
             agent_sandbox = true to run it contained, or [sandbox] isolation_floor = \"off\" \
             to allow uncontained queue agents",
            floor.as_str()
        )),
        OnFloorMiss::Degrade => AgentDispatch::RunDegraded(
            None,
            format!(
                "queue agent running uncontained on the host under the explicit [sandbox] isolation floor `{}` (on_floor_miss = \"degrade\")",
                floor.as_str()
            ),
        ),
    }
}

fn effective_agent_sandbox(
    full: &thegn_core::config::Config,
    worktree: &str,
) -> Result<thegn_core::config::SandboxConfig, String> {
    let worktree_path = std::path::Path::new(worktree);
    let repo_root = crate::merge_ops::repo_root_of(worktree_path)
        .ok_or_else(|| format!("could not resolve the repository root for {worktree}"))?;
    effective_agent_sandbox_at(full, &repo_root, worktree_path)
}

fn effective_agent_sandbox_at(
    full: &thegn_core::config::Config,
    repo_root: &std::path::Path,
    worktree: &std::path::Path,
) -> Result<thegn_core::config::SandboxConfig, String> {
    let db = thegn_core::db::Db::open().map_err(|error| {
        format!("could not read the worktree sandbox selection; refusing queued agent: {error:#}")
    })?;
    effective_agent_sandbox_at_with_db(full, repo_root, worktree, &db)
}

fn effective_agent_sandbox_at_with_db(
    full: &thegn_core::config::Config,
    repo_root: &std::path::Path,
    worktree: &std::path::Path,
    db: &thegn_core::db::Db,
) -> Result<thegn_core::config::SandboxConfig, String> {
    if let Some(conflict) = thegn_core::config::repo_overlay_conflict(repo_root) {
        return Err(format!(
            "refusing to run the queued agent without the repo's sandbox policy: {conflict}"
        ));
    }
    if let Some(parse_error) = thegn_core::config::repo_overlay_parse_error(repo_root) {
        return Err(format!(
            "{} failed to parse; refusing to run the queued agent without the repo's sandbox policy",
            parse_error.path.display()
        ));
    }
    let loc = thegn_core::remote::GitLoc::Local(worktree.to_path_buf());
    let selected = db
        .effective_env_selection(&worktree.to_string_lossy(), &repo_root.to_string_lossy())
        .map_err(|error| {
            format!(
                "could not read the worktree sandbox selection; refusing queued agent: {error:#}"
            )
        })?;
    let mut env = full.resolve_env(repo_root, &loc, worktree, &selected);
    if env.unresolved_selection || env.is_remote() {
        return Err(format!(
            "queued agents run only on the local host; the effective env `{}` is remote/unresolved",
            env.name
        ));
    }
    crate::handlers::repo_trust::apply_zone(db, full, &worktree.to_string_lossy(), &mut env)
        .map_err(|error| format!("{error:#}; refusing queued agent without its zone policy"))?;
    Ok(env.sandbox)
}

/// Resolve the queue fixer's sandbox. The Git write exception is applied only
/// to this dispatch path; panes and sealed gates retain the configured policy.
fn effective_queue_fixer_sandbox(
    full: &thegn_core::config::Config,
    worktree: &str,
) -> Result<thegn_core::config::SandboxConfig, String> {
    let worktree_path = std::path::Path::new(worktree);
    let repo_root = crate::merge_ops::repo_root_of(worktree_path)
        .ok_or_else(|| format!("could not resolve the repository root for {worktree}"))?;
    effective_queue_fixer_sandbox_at(full, &repo_root, worktree_path)
}

fn effective_queue_fixer_sandbox_with_db(
    full: &thegn_core::config::Config,
    worktree: &str,
    db: &thegn_core::db::Db,
) -> Result<thegn_core::config::SandboxConfig, String> {
    let worktree_path = std::path::Path::new(worktree);
    let repo_root = crate::merge_ops::repo_root_of(worktree_path)
        .ok_or_else(|| format!("could not resolve the repository root for {worktree}"))?;
    let mut sandbox = effective_agent_sandbox_at_with_db(full, &repo_root, worktree_path, db)?;
    sandbox.git.mode = thegn_core::config::SandboxGitMode::Full;
    sandbox.git.credential = thegn_core::config::GitCredential::None;
    sandbox.git.deploy_key.clear();
    Ok(sandbox)
}

fn effective_queue_fixer_sandbox_at(
    full: &thegn_core::config::Config,
    repo_root: &std::path::Path,
    worktree: &std::path::Path,
) -> Result<thegn_core::config::SandboxConfig, String> {
    let mut sandbox = effective_agent_sandbox_at(full, repo_root, worktree)?;
    // Queue fixers commit the repair on the queued branch themselves. Keep
    // the repo's sandbox placement, profile, network and other policy, while
    // allowing this worker to update git metadata (including top-level refs).
    sandbox.git.mode = thegn_core::config::SandboxGitMode::Full;
    sandbox.git.credential = thegn_core::config::GitCredential::None;
    sandbox.git.deploy_key.clear();
    Ok(sandbox)
}

#[cfg(test)]
fn agent_floor_gate_with_effective(
    full: &thegn_core::config::Config,
    worktree: &str,
    floor: thegn_core::config::IsolationFloor,
    on_miss: thegn_core::config::OnFloorMiss,
    effective: Result<thegn_core::config::SandboxConfig, String>,
) -> AgentDispatch {
    agent_floor_gate_with_effective_check(full, worktree, floor, on_miss, effective, |_| None)
}

fn agent_floor_gate_with_effective_check(
    full: &thegn_core::config::Config,
    worktree: &str,
    floor: thegn_core::config::IsolationFloor,
    on_miss: thegn_core::config::OnFloorMiss,
    effective: Result<thegn_core::config::SandboxConfig, String>,
    check: impl FnOnce(&thegn_core::sandbox::SandboxSpec) -> Option<String>,
) -> AgentDispatch {
    let effective = match effective {
        Ok(effective) => effective,
        Err(reason) => return AgentDispatch::InfraHold(reason),
    };
    let db = match thegn_core::db::Db::open() {
        Ok(db) => db,
        Err(error) => {
            return AgentDispatch::InfraHold(format!(
                "could not read the worktree isolation pin; refusing queued agent: {error:#}"
            ));
        }
    };
    agent_floor_gate_with_effective_check_and_db(
        full,
        &db,
        worktree,
        floor,
        on_miss,
        Ok(effective),
        check,
    )
}

fn agent_floor_gate_with_effective_check_and_db(
    full: &thegn_core::config::Config,
    db: &thegn_core::db::Db,
    worktree: &str,
    floor: thegn_core::config::IsolationFloor,
    on_miss: thegn_core::config::OnFloorMiss,
    effective: Result<thegn_core::config::SandboxConfig, String>,
    check: impl FnOnce(&thegn_core::sandbox::SandboxSpec) -> Option<String>,
) -> AgentDispatch {
    use thegn_core::sandbox_floor::{AgentGate, queue_agent_gate};
    let effective = match effective {
        Ok(effective) => effective,
        Err(reason) => return AgentDispatch::InfraHold(reason),
    };
    let effective = credential_free_sandbox(effective);
    let loc = thegn_core::remote::GitLoc::Local(std::path::PathBuf::from(worktree));
    let name = std::path::Path::new(worktree)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("agent-task");
    let pinned_profile = match db.worktree_sandbox_profile(worktree) {
        Ok(profile) => profile,
        Err(error) => {
            return AgentDispatch::InfraHold(format!(
                "could not read the worktree isolation pin; refusing queued agent: {error:#}"
            ));
        }
    };
    let global = thegn_core::config::SandboxConfig {
        profile: pinned_profile.unwrap_or(full.sandbox.profile),
        ..full.sandbox.clone()
    };
    // `None` ⇒ the sandbox couldn't be established (disabled, or the chain
    // resolved to the host) — a broken boundary under a demanded floor.
    // `Err` ⇒ `on_missing = "fail"` refused the host: hold this handoff.
    let spec = match thegn_core::sandbox::resolve(&effective, &loc, name) {
        Ok(spec) => spec.map(|spec| scope_agent_spec(spec, worktree)),
        Err(error) => return AgentDispatch::InfraHold(error.to_string()),
    };
    // THE-215: a sealed profile whose sandbox could not be established must not
    // run the agent on the host — no spec skips the home gate below, so refuse.
    if spec.is_none() && (effective.profile.hides_home() || global.profile.hides_home()) {
        let profile = if global.profile.hides_home() {
            global.profile
        } else {
            effective.profile
        };
        return AgentDispatch::InfraHold(format!(
            "profile `{}` requires a sandbox that hides $HOME, but none could be established \
             for {worktree}; {}",
            profile.as_str(),
            thegn_core::sandbox_floor::standard_switch_hint(Some(worktree))
        ));
    }
    let Some(spec) = spec else {
        return AgentDispatch::InfraHold(format!(
            "no sandbox could be established for the queued agent in {worktree} (backend `{}`); autonomous agents never fall back to the host — start a container runtime (see `thegn doctor`), or set the queue's agent_sandbox = false with [sandbox] isolation_floor = \"off\" to run it on the host credential-free",
            effective.backend.as_str()
        ));
    };
    // THE-215: a sealed launch that would expose the host `$HOME` is an
    // infrastructure failure under a demanded floor, same as a missed floor.
    if let Some(miss) = thegn_core::sandbox_floor::home_gate(&spec) {
        return AgentDispatch::InfraHold(miss);
    }
    let best = thegn_core::sandbox_compose::compose_admission_isolation(&spec);
    let resolved = Some(best);
    let global_gate = queue_agent_gate(&global, floor, on_miss, resolved, best);
    let effective_gate = queue_agent_gate(&effective, floor, on_miss, resolved, best);
    let dispatch = match stricter_agent_gate(global_gate, effective_gate) {
        AgentGate::Run => AgentDispatch::Run(Some(spec)),
        AgentGate::RunDegraded(w) => AgentDispatch::RunDegraded(Some(spec), w),
        AgentGate::InfraHold(r) => AgentDispatch::InfraHold(r),
    };
    let dispatch = check_dispatch_before_provision(dispatch, check);
    hold_unready_worker(provision_dispatch(dispatch, &|spec| {
        let report =
            thegn_core::sandbox::ensure_attested(spec, &crate::daemon::compose_guard(&full.daemon))
                .map_err(|error| thegn_core::sandbox::refusal_context(&error))?;
        let warning = compose_unverified_warning(spec, &report);
        thegn_core::sandbox_preflight::preflight_exec(spec)?;
        Ok(warning)
    }))
}

fn stricter_agent_gate(
    global: thegn_core::sandbox_floor::AgentGate,
    effective: thegn_core::sandbox_floor::AgentGate,
) -> thegn_core::sandbox_floor::AgentGate {
    use thegn_core::sandbox_floor::AgentGate;
    let severity = |gate: &AgentGate| match gate {
        AgentGate::Run => 0,
        AgentGate::RunDegraded(_) => 1,
        AgentGate::InfraHold(_) => 2,
    };
    if severity(&effective) > severity(&global) {
        effective
    } else {
        global
    }
}

/// Run the agent to completion and preserve whether it started, exited, or was interrupted.
///
/// **The exit code is advisory.** Callers decide by re-checking the world (the
/// merge queue re-attempts the fold), because an agent can exit non-zero having
/// committed a good fix, or exit zero having done nothing.
#[cfg(unix)]
pub(crate) fn run_outcome_cancellable(
    task: &AgentTaskRun<'_>,
    cancel: &std::sync::atomic::AtomicBool,
) -> AgentRunVerdict {
    use std::process::{Command, Stdio};
    use thegn_core::util;

    let prompt_file = if uses_prompt_file(task.command_template) {
        if let Err(reason) = check_agent_payload(task.prompt) {
            tracing::warn!(target: "thegn::agent", kind = %task.kind, %reason, "prompt over the payload budget; not dispatching");
            return AgentRunVerdict::NotStarted(reason);
        }
        let dir = match prompt_file_dir(task.worktree, task.sandbox.as_ref()) {
            Ok(dir) => dir,
            Err(reason) => {
                tracing::warn!(target: "thegn::agent", kind = %task.kind, %reason, "cannot prepare prompt file; not dispatching");
                return AgentRunVerdict::NotStarted(reason);
            }
        };
        match write_prompt_file(dir, task.prompt) {
            Ok(file) => Some(file),
            Err(reason) => {
                tracing::warn!(target: "thegn::agent", kind = %task.kind, %reason, "cannot write prompt file; not dispatching");
                return AgentRunVerdict::NotStarted(reason);
            }
        }
    } else {
        None
    };
    let prompt_vars = match &prompt_file {
        Some(file) => {
            let Some(path) = file.path().to_str() else {
                return AgentRunVerdict::NotStarted(
                    "{prompt_file}: prompt file path is not valid UTF-8".into(),
                );
            };
            task.vars.clone().set("prompt_file", path)
        }
        None => task.vars.clone(),
    };
    let (command, kept_prompt_bytes) = match fit_command(
        task.command_template,
        task.prompt,
        &prompt_vars,
    ) {
        Ok(Some(fit)) => fit,
        Ok(None) => {
            tracing::warn!(
                target: "thegn::agent",
                kind = %task.kind,
                prompt_bytes = task.prompt.len(),
                max_command_bytes = MAX_RENDERED_COMMAND_BYTES,
                "agent command exceeds the safe argument limit even without the prompt; not dispatching"
            );
            return AgentRunVerdict::NotStarted(
                "agent command exceeds the safe argument limit even without the prompt".into(),
            );
        }
        Err(e) => {
            // Validation runs at config time; reaching here means a template
            // slipped through, so say so rather than spawning nonsense.
            tracing::warn!(
                target: "thegn::agent",
                kind = %task.kind,
                error = %e,
                "agent command template is invalid; not dispatching"
            );
            return AgentRunVerdict::NotStarted(
                "agent command template is invalid; not dispatching".into(),
            );
        }
    };
    if kept_prompt_bytes < task.prompt.len() {
        tracing::warn!(
            target: "thegn::agent",
            kind = %task.kind,
            original_prompt_bytes = task.prompt.len(),
            kept_prompt_bytes,
            rendered_command_bytes = command.len(),
            "agent prompt was bounded to fit the rendered command; task data omitted"
        );
    }
    if prompt_env(task).is_some() && task.prompt.len() > MAX_RENDERED_COMMAND_BYTES {
        tracing::warn!(
            target: "thegn::agent",
            kind = %task.kind,
            bounded_env_copies = if matches!(task.kind, TaskKind::MergeConflict | TaskKind::GateFailure) {
                "THEGN_TASK_PROMPT,THEGN_MERGE_PROMPT"
            } else {
                "THEGN_TASK_PROMPT"
            },
            original_prompt_bytes = task.prompt.len(),
            max_env_bytes = MAX_RENDERED_COMMAND_BYTES,
            "agent prompt was bounded to fit the environment; task data omitted"
        );
    }

    // Join the shared aggregate slice, like the fold gate and every interactive
    // pane. A queue handoff runs a coding agent unattended — it must not be the
    // one thing on the box with no ceiling. When the queue opted into the sandbox
    // (floor already cleared by `agent_floor_gate`), run the command INSIDE the
    // resolved sandbox first, then join the slice on top.
    let (inner_argv, _secret_env_file, scrubbed_bus) = match &task.sandbox {
        Some(spec) => match thegn_core::sandbox::enter_argv_guarded_background(spec, &command) {
            Ok(guarded) => {
                let (argv, env_file) = guarded.into_parts();
                (argv, env_file, true)
            }
            Err(error) => {
                let reason = format!(
                    "{}; refusing queued agent sandbox launch ({error})",
                    error.remediation_hint()
                );
                tracing::error!(
                    target: "thegn::agent",
                    %reason,
                    "queued agent sandbox launch refused"
                );
                return AgentRunVerdict::NotStarted(reason);
            }
        },
        None => (
            vec![util::shell(), "-lc".to_string(), command.clone()],
            None,
            false,
        ),
    };
    // Keep a secret env-file until the bounded runner has waited for the child.
    let tag = thegn_core::sandbox_cpucap::ScopeTag {
        kind: thegn_core::sandbox_cpucap::ScopeKind::Agent,
        worktree: task.worktree.to_string(),
    };
    let argv = if scrubbed_bus {
        thegn_core::sandbox_cpucap::wrap_background_argv_tagged_scrubbed(inner_argv, &tag)
    } else {
        thegn_core::sandbox_cpucap::wrap_background_argv_tagged(inner_argv, &tag)
    };

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(task.worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("THEGN_TASK_KIND", task.kind.as_str())
        .env("THEGN_WORKTREE", task.worktree);
    if let Some((key, value)) = prompt_env(task) {
        cmd.env(
            key,
            thegn_core::agent_task::bound_text(value, MAX_RENDERED_COMMAND_BYTES),
        );
    }
    if task.credential_free {
        cmd.env_clear();
        for (key, value) in credential_free_env_os(std::env::vars_os()) {
            cmd.env(key, value);
        }
        for (key, value) in AGENT_GIT_CONFIG {
            cmd.env(key, value);
        }
        // Re-add the task context after clearing the inherited environment.
        cmd.env("THEGN_TASK_KIND", task.kind.as_str())
            .env("THEGN_WORKTREE", task.worktree);
        if let Some((key, value)) = prompt_env(task) {
            cmd.env(
                key,
                thegn_core::agent_task::bound_text(value, MAX_RENDERED_COMMAND_BYTES),
            );
        }
    }
    // Whatever this process inherited, the agent runs in the selected instance
    // only: stale routing variables are removed and this instance's own are
    // installed. A credential-free task gets no installation locators (HOME,
    // state and config roots), so its sealed environment only loses routing.
    crate::cmd::instance::apply_to_command(&mut cmd, !task.credential_free);
    for (k, v) in legacy_env(task) {
        cmd.env(k, v);
    }
    // Defense in depth: the agent's git must target its cwd, not an inherited
    // GIT_DIR/GIT_INDEX_FILE (mirrors task.rs::build_capped_command).
    for var in util::GIT_ENV_VARS {
        cmd.env_remove(var);
    }

    // Own group/job; bounded, drained, and reaped by `bounded::run_bounded`.
    let result = bounded::run_bounded(
        &mut cmd,
        bounded::effective_timeout(task.timeout_secs),
        cancel,
    );
    // Remove the ephemeral prompt after the bounded runner has reaped the child,
    // on every outcome (exit, failure, timeout, or cancellation).
    drop(prompt_file);
    let stderr_tail = {
        let t = &result.stderr.bytes;
        let from = t.len().saturating_sub(2048);
        String::from_utf8_lossy(&t[from..]).into_owned()
    };
    let outcome = &result.outcome;
    let error = match outcome {
        bounded::AgentRunOutcome::Spawn(e) | bounded::AgentRunOutcome::Reap(e) => {
            Some(e.to_string())
        }
        _ => None,
    };
    let verdict =
        bounded::verdict_for_run(&argv, outcome, &result.stderr.bytes, task.sandbox.is_some());
    match outcome {
        bounded::AgentRunOutcome::TimedOut
        | bounded::AgentRunOutcome::Unsettled
        | bounded::AgentRunOutcome::Spawn(_)
        | bounded::AgentRunOutcome::Reap(_) => tracing::warn!(
            target: "thegn::agent",
            kind = %task.kind,
            outcome = ?outcome,
            error = error.as_deref().unwrap_or(""),
            infrastructure = verdict.is_infrastructure(),
            stdout_bytes = result.stdout.total,
            stdout_truncated = result.stdout.truncated,
            stderr_bytes = result.stderr.total,
            stderr_truncated = result.stderr.truncated,
            stderr_tail = %stderr_tail,
            "agent run did not complete cleanly"
        ),
        _ => tracing::debug!(
            target: "thegn::agent",
            kind = %task.kind,
            outcome = ?outcome,
            error = error.as_deref().unwrap_or(""),
            infrastructure = verdict.is_infrastructure(),
            stdout_bytes = result.stdout.total,
            stdout_truncated = result.stdout.truncated,
            stderr_bytes = result.stderr.total,
            stderr_truncated = result.stderr.truncated,
            stderr_tail = %stderr_tail,
            "agent run finished"
        ),
    }
    verdict
}

/// Run the agent to completion and preserve whether it started, exited, or was interrupted.
///
/// **The exit code is advisory.** Callers decide by re-checking the world (the
/// merge queue re-attempts the fold), because an agent can exit non-zero having
/// committed a good fix, or exit zero having done nothing.
pub(crate) fn run_outcome(task: &AgentTaskRun<'_>) -> AgentRunVerdict {
    static NEVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    run_outcome_cancellable(task, &NEVER)
}

/// Run an already-built command (a headless Lead turn, `lead::wake`) through
/// the bounded runner: its own group, the deadline, `cancel`, drained and
/// fully reaped. `Ok(())` only on exit 0; anything else is the verdict as
/// text. Refused off unix, where the bounded runner does not exist (callers
/// check [`headless_unsupported`] first).
pub(crate) fn run_command_bounded(
    cmd: &mut std::process::Command,
    timeout_secs: u64,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(), String> {
    #[cfg(unix)]
    {
        let run = bounded::run_bounded(cmd, bounded::effective_timeout(timeout_secs), cancel);
        // Not sandboxed in the exit-code sense: no container engine sits in
        // front of this command (the headless Lead's bwrap/seatbelt wrapper
        // reports its own setup failures as exit 1), so an exit 125 is the
        // command's own and must not read as a sandbox-engine refusal.
        match bounded::verdict(&run.outcome, false) {
            AgentRunVerdict::Exited(Some(0)) => Ok(()),
            other => {
                let tail = &run.stderr.bytes[run.stderr.bytes.len().saturating_sub(2048)..];
                tracing::warn!(
                    target: "thegn::agent",
                    verdict = ?other,
                    stderr_tail = %String::from_utf8_lossy(tail),
                    "bounded command did not succeed"
                );
                Err(match other {
                    AgentRunVerdict::Exited(Some(code)) => format!("exited {code}"),
                    AgentRunVerdict::Exited(None) => "killed by a signal".into(),
                    AgentRunVerdict::Interrupted(why) => format!("interrupted: {why}"),
                    AgentRunVerdict::NotStarted(why) => format!("not started: {why}"),
                })
            }
        }
    }
    #[cfg(not(unix))]
    {
        let (_cmd, _timeout_secs, _cancel) = (cmd, timeout_secs, cancel);
        Err(headless_unsupported().unwrap_or_else(|| "unsupported on this platform".into()))
    }
}

/// Bounded, drained, fully reaped execution of one agent process group (unix).
///
/// `thegn_proc` owns process-group supervision, pipe polling, output retention,
/// and reaping. This adapter keeps the agent-specific limits and outcome model.
#[cfg(unix)]
pub(crate) mod bounded {
    use std::process::Command;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use thegn_proc::{Capture, End, GroupState, Leader, Limits, Run, Stream};

    /// Finite stand-in for `timeout_secs = 0` ("no watchdog"): an unbounded
    /// agent run would hold a queue claim forever.
    pub(crate) const AGENT_CEILING: Duration = Duration::from_secs(6 * 60 * 60);
    /// No configured deadline may exceed this (also keeps `Instant` math safe).
    pub(crate) const MAX_TIMEOUT: Duration = Duration::from_secs(30 * 24 * 60 * 60);
    /// After the leader exits, how long the rest of its group may keep running.
    pub(crate) const QUIESCE_AFTER_LEADER: Duration = Duration::from_secs(15);
    const TERM_GRACE: Duration = Duration::from_secs(2);
    const KILL_SETTLE: Duration = Duration::from_secs(1);
    const READER_GRACE: Duration = Duration::from_millis(500);
    /// Retained output per stream (the tail) and across both streams.
    pub(crate) const RETAIN_PER_STREAM: usize = 32 * 1024;
    pub(crate) const RETAIN_AGGREGATE: usize = 48 * 1024;

    /// Map the configured seconds to the enforced deadline: 0 gets the ceiling.
    pub(crate) fn effective_timeout(secs: u64) -> Duration {
        if secs == 0 {
            AGENT_CEILING
        } else {
            Duration::from_secs(secs).min(MAX_TIMEOUT)
        }
    }

    #[derive(Debug)]
    pub(crate) enum AgentRunOutcome {
        Exited(std::process::ExitStatus),
        TimedOut,
        Cancelled,
        Unsettled,
        Spawn(std::io::Error),
        Reap(std::io::Error),
    }

    impl AgentRunOutcome {
        #[cfg(test)]
        pub(crate) fn success(&self) -> bool {
            matches!(self, Self::Exited(status) if status.success())
        }

        /// Not a verdict on the agent's work: the run was cut short, or could
        /// not be supervised. Callers must re-check the world, not blame code.
        #[cfg(test)]
        pub(crate) fn is_infrastructure(&self) -> bool {
            !matches!(self, Self::Exited(_))
        }
    }

    pub(crate) fn verdict(outcome: &AgentRunOutcome, sandboxed: bool) -> super::AgentRunVerdict {
        use super::AgentRunVerdict;

        match outcome {
            AgentRunOutcome::Spawn(error) => {
                AgentRunVerdict::NotStarted(format!("agent failed to spawn: {error}"))
            }
            AgentRunOutcome::Exited(status) => match status.code() {
                Some(code @ (126 | 127)) => AgentRunVerdict::NotStarted(format!(
                    "agent command could not be executed (exit {code})"
                )),
                Some(125) if sandboxed => AgentRunVerdict::NotStarted(
                    "sandbox engine refused the agent entry (exit 125)".into(),
                ),
                code => AgentRunVerdict::Exited(code),
            },
            AgentRunOutcome::TimedOut => AgentRunVerdict::Interrupted("timed out".into()),
            AgentRunOutcome::Cancelled => AgentRunVerdict::Interrupted("cancelled".into()),
            AgentRunOutcome::Unsettled => {
                AgentRunVerdict::Interrupted("unsettled process group".into())
            }
            AgentRunOutcome::Reap(error) => {
                AgentRunVerdict::Interrupted(format!("could not reap: {error}"))
            }
        }
    }

    /// A systemd user-scope bus failure happens before the agent starts, so it
    /// is an infrastructure hold even though `systemd-run` exits nonzero.
    pub(crate) fn scope_bus_failure(
        argv: &[String],
        outcome: &AgentRunOutcome,
        stderr: &[u8],
    ) -> Option<String> {
        let status = match outcome {
            AgentRunOutcome::Exited(status) if !status.success() => status,
            _ => return None,
        };
        let wrapper = argv
            .iter()
            .position(|word| word == "systemd-run")
            .is_some_and(|index| {
                (argv[..index]
                    .iter()
                    .any(|word| word.starts_with("XDG_RUNTIME_DIR="))
                    || argv[..index]
                        .iter()
                        .any(|word| word.starts_with("DBUS_SESSION_BUS_ADDRESS=")))
                    && argv[index..].iter().any(|word| word == "--scope")
            });
        let stderr = String::from_utf8_lossy(stderr);
        let wrapper_error = [
            "Failed to connect to bus:",
            "Failed to start transient scope unit:",
            "Failed to start scope:",
        ]
        .iter()
        .any(|diagnostic| stderr.contains(diagnostic));
        if !wrapper || !wrapper_error {
            return None;
        }
        Some(format!(
            "systemd scope could not start the agent (exit {}): {}",
            status
                .code()
                .map_or_else(|| "signal".to_string(), |code| code.to_string()),
            stderr.trim()
        ))
    }

    pub(crate) fn verdict_for_run(
        argv: &[String],
        outcome: &AgentRunOutcome,
        stderr: &[u8],
        sandboxed: bool,
    ) -> super::AgentRunVerdict {
        scope_bus_failure(argv, outcome, stderr)
            .map(super::AgentRunVerdict::NotStarted)
            .unwrap_or_else(|| verdict(outcome, sandboxed))
    }

    #[derive(Debug)]
    pub(crate) struct AgentRun {
        pub outcome: AgentRunOutcome,
        pub stdout: Capture,
        pub stderr: Capture,
    }

    /// Spawn `cmd` in its own group and run it to a bounded, fully reaped end.
    pub(crate) fn run_bounded(
        cmd: &mut Command,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> AgentRun {
        run_bounded_with(cmd, timeout, QUIESCE_AFTER_LEADER, cancel)
    }

    fn run_bounded_with(
        cmd: &mut Command,
        timeout: Duration,
        quiesce: Duration,
        cancel: &AtomicBool,
    ) -> AgentRun {
        let limits = Limits {
            quiesce_after_leader: Some(quiesce),
            term_grace: TERM_GRACE,
            kill_settle: KILL_SETTLE,
            reader_grace: READER_GRACE,
            stdout: Stream::Tail {
                cap: RETAIN_PER_STREAM,
            },
            stderr: Stream::Tail {
                cap: RETAIN_PER_STREAM,
            },
            aggregate_tail_cap: Some(RETAIN_AGGREGATE),
            ..Limits::silent(timeout)
        };
        let run = thegn_proc::run(cmd, &limits, cancel);
        if let End::Spawn(error) = &run.end {
            tracing::warn!(target: "thegn::agent", error = %error, "agent failed to spawn");
        }
        if run.leader_exited_first
            && matches!(run.group, GroupState::Terminated | GroupState::Survivors)
        {
            tracing::warn!(
                target: "thegn::agent",
                "agent exited but its descendants outlived the run; terminating the group"
            );
        }
        classify(run)
    }

    /// Preserve the agent queue's historical distinction between an execution
    /// result and a run that could not be fully supervised.
    fn classify(run: Run) -> AgentRun {
        let Run {
            end,
            group,
            leader,
            stdout,
            stderr,
            ..
        } = run;
        let outcome = match (end, group, leader) {
            (End::Spawn(error), _, _) => AgentRunOutcome::Spawn(error),
            (End::Supervise(error), _, _) => AgentRunOutcome::Reap(error),
            (_, _, Leader::Detached | Leader::NotSpawned) => AgentRunOutcome::Unsettled,
            (_, _, Leader::ReapFailed(error)) => AgentRunOutcome::Reap(error),
            (End::Cancelled, _, Leader::Reaped(_)) => AgentRunOutcome::Cancelled,
            (End::TimedOut, GroupState::Terminated | GroupState::Drained, Leader::Reaped(_)) => {
                AgentRunOutcome::TimedOut
            }
            (
                End::TimedOut,
                GroupState::Survivors | GroupState::Unknown | GroupState::Detached,
                Leader::Reaped(_),
            ) => AgentRunOutcome::Unsettled,
            (End::LeaderExited, _, Leader::Reaped(status)) => AgentRunOutcome::Exited(status),
            // Tail streams cannot trigger OutputLimit; treat it as infrastructure, never success.
            (End::OutputLimit(_), _, Leader::Reaped(_)) => AgentRunOutcome::Unsettled,
        };
        AgentRun {
            outcome,
            stdout,
            stderr,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::process::ExitStatusExt;
        use std::sync::Arc;
        use std::sync::atomic::Ordering;
        use std::time::Instant;

        fn sh(script: &str) -> Command {
            let mut c = Command::new("sh");
            c.args(["-c", script])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            c
        }

        fn alive(pid: i32) -> bool {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(s) => s
                    .rsplit_once(')')
                    .and_then(|(_, r)| r.split_whitespace().next().map(|st| st != "Z"))
                    .unwrap_or(false),
                // No /proc: fall back to signal 0.
                Err(_) if !std::path::Path::new("/proc/self").exists() => {
                    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
                }
                Err(_) => false,
            }
        }

        fn pid_from(path: &std::path::Path) -> i32 {
            for _ in 0..200 {
                if let Ok(s) = std::fs::read_to_string(path)
                    && let Ok(p) = s.trim().parse()
                {
                    return p;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("pid file never written");
        }

        fn run(script: &str, timeout: Duration) -> AgentRun {
            run_bounded(&mut sh(script), timeout, &AtomicBool::new(false))
        }

        #[test]
        fn verdict_classifies_not_started_and_interrupted_runs() {
            let status = |code| std::process::ExitStatus::from_raw(code << 8);
            for code in [126, 127] {
                assert!(matches!(
                    verdict(&AgentRunOutcome::Exited(status(code)), false),
                    super::super::AgentRunVerdict::NotStarted(_)
                ));
                assert!(matches!(
                    verdict(&AgentRunOutcome::Exited(status(code)), true),
                    super::super::AgentRunVerdict::NotStarted(_)
                ));
            }
            assert!(matches!(
                verdict(&AgentRunOutcome::Exited(status(125)), true),
                super::super::AgentRunVerdict::NotStarted(_)
            ));
            assert_eq!(
                verdict(&AgentRunOutcome::Exited(status(125)), false),
                super::super::AgentRunVerdict::Exited(Some(125))
            );
            assert_eq!(
                verdict(&AgentRunOutcome::Exited(status(0)), false),
                super::super::AgentRunVerdict::Exited(Some(0))
            );
            assert_eq!(
                verdict(&AgentRunOutcome::Exited(status(1)), false),
                super::super::AgentRunVerdict::Exited(Some(1))
            );
            assert!(matches!(
                verdict(&AgentRunOutcome::TimedOut, false),
                super::super::AgentRunVerdict::Interrupted(_)
            ));
            assert!(matches!(
                verdict(&AgentRunOutcome::Cancelled, false),
                super::super::AgentRunVerdict::Interrupted(_)
            ));
            assert!(matches!(
                verdict(&AgentRunOutcome::Unsettled, false),
                super::super::AgentRunVerdict::Interrupted(_)
            ));
            assert!(matches!(
                verdict(&AgentRunOutcome::Reap(std::io::Error::other("x")), false),
                super::super::AgentRunVerdict::Interrupted(_)
            ));
            assert!(matches!(
                verdict(&AgentRunOutcome::Spawn(std::io::Error::other("x")), false),
                super::super::AgentRunVerdict::NotStarted(_)
            ));
        }

        #[test]
        fn systemd_bus_bringup_failure_is_infrastructure() {
            let status = std::process::ExitStatus::from_raw(1 << 8);
            let outcome = AgentRunOutcome::Exited(status);
            let argv = [
                "env",
                "XDG_RUNTIME_DIR=/runtime/test",
                "DBUS_SESSION_BUS_ADDRESS=unix:path=/runtime/test/bus",
                "systemd-run",
                "--user",
                "--scope",
                "--",
                "env",
                "-u",
                "XDG_RUNTIME_DIR",
                "-u",
                "DBUS_SESSION_BUS_ADDRESS",
                "bwrap",
            ]
            .map(str::to_owned);
            let verdict = verdict_for_run(
                &argv,
                &outcome,
                b"Failed to connect to bus: No medium found\n",
                true,
            );
            let reason = verdict.not_started().expect("scope setup failure is held");
            assert!(reason.contains("Failed to connect to bus"), "{reason}");
            assert_eq!(
                verdict.not_started(),
                Some(
                    "systemd scope could not start the agent (exit 1): Failed to connect to bus: No medium found"
                )
            );
            let refused = verdict_for_run(
                &argv,
                &outcome,
                b"Failed to start transient scope unit: unit refused\n",
                true,
            );
            assert!(
                refused
                    .not_started()
                    .is_some_and(|why| why.contains("unit refused"))
            );
            assert!(matches!(
                verdict_for_run(
                    &["agent".into()],
                    &outcome,
                    b"Failed to connect to bus: No medium found\n",
                    true,
                ),
                super::super::AgentRunVerdict::Exited(Some(1))
            ));
            assert!(
                scope_bus_failure(&["agent".into()], &outcome, b"Failed to connect to bus")
                    .is_none()
            );
        }

        const MIB2: usize = 2 << 20;

        #[test]
        fn stdout_flood_past_the_cap_does_not_block_or_sigpipe() {
            // A SIGPIPE'd writer would make the pipeline fail.
            let r = run(
                &format!("head -c {MIB2} /dev/zero | tr '\\0' x"),
                Duration::from_secs(20),
            );
            assert!(r.outcome.success(), "{:?}", r.outcome);
            assert_eq!(r.stdout.total, MIB2 as u64);
            assert_eq!(r.stdout.bytes.len(), RETAIN_PER_STREAM);
            assert!(r.stdout.truncated);
        }

        #[test]
        fn stderr_flood_past_the_cap_does_not_block() {
            let r = run(
                &format!("head -c {MIB2} /dev/zero | tr '\\0' e >&2"),
                Duration::from_secs(20),
            );
            assert!(r.outcome.success(), "{:?}", r.outcome);
            assert_eq!(r.stderr.total, MIB2 as u64);
            assert!(r.stderr.truncated);
        }

        #[test]
        fn simultaneous_floods_respect_per_stream_and_aggregate_caps() {
            let r = run(
                &format!(
                    "(head -c {MIB2} /dev/zero | tr '\\0' o) & head -c {MIB2} /dev/zero | tr '\\0' e >&2; wait"
                ),
                Duration::from_secs(30),
            );
            assert!(r.outcome.success(), "{:?}", r.outcome);
            assert_eq!(r.stdout.total, MIB2 as u64);
            assert_eq!(r.stderr.total, MIB2 as u64);
            assert!(r.stdout.bytes.len() <= RETAIN_PER_STREAM);
            assert!(r.stderr.bytes.len() <= RETAIN_PER_STREAM);
            assert!(r.stdout.bytes.len() + r.stderr.bytes.len() <= RETAIN_AGGREGATE);
            assert!(r.stdout.truncated && r.stderr.truncated);
        }

        #[test]
        fn small_output_is_retained_untruncated() {
            let r = run("echo hi; echo oops >&2", Duration::from_secs(10));
            assert_eq!(r.stdout.bytes, b"hi\n");
            assert_eq!(r.stderr.bytes, b"oops\n");
            assert!(!r.stdout.truncated && !r.stderr.truncated);
        }

        #[test]
        fn early_exit_with_a_background_descendant_holding_the_pipes_is_bounded() {
            let dir = tempfile::tempdir().unwrap();
            let pidf = dir.path().join("pid");
            let started = Instant::now();
            let r = run_bounded_with(
                &mut sh(&format!("sleep 300 & echo $! > {}; exit 0", pidf.display())),
                Duration::from_secs(60),
                Duration::from_secs(1),
                &AtomicBool::new(false),
            );
            assert!(matches!(r.outcome, AgentRunOutcome::Exited(s) if s.success()));
            assert!(started.elapsed() < Duration::from_secs(1) + Duration::from_secs(6));
            assert!(!alive(pid_from(&pidf)), "descendant survived the run");
        }

        #[test]
        fn leftover_background_child_is_killed_after_the_quiesce_window() {
            let dir = tempfile::tempdir().unwrap();
            let pidf = dir.path().join("pid");
            let started = Instant::now();
            let r = run(
                &format!("sleep 300 & echo $! > {}; exit 0", pidf.display()),
                Duration::from_secs(120),
            );
            assert!(matches!(r.outcome, AgentRunOutcome::Exited(s) if s.success()));
            let took = started.elapsed();
            assert!(
                took >= QUIESCE_AFTER_LEADER - Duration::from_secs(1),
                "{took:?}"
            );
            assert!(
                took < QUIESCE_AFTER_LEADER + Duration::from_secs(6),
                "{took:?}"
            );
            assert!(
                !alive(pid_from(&pidf)),
                "sleeper survived and was not reaped"
            );
        }

        #[test]
        fn term_resistant_descendant_is_killed_and_nothing_lingers() {
            let dir = tempfile::tempdir().unwrap();
            let pidf = dir.path().join("pid");
            let started = Instant::now();
            let r = run_bounded_with(
                &mut sh(&format!(
                    "(trap '' TERM; while :; do sleep 1; done) & echo $! > {}; exit 0",
                    pidf.display()
                )),
                Duration::from_secs(60),
                Duration::from_secs(1),
                &AtomicBool::new(false),
            );
            assert!(matches!(r.outcome, AgentRunOutcome::Exited(_)));
            assert!(started.elapsed() < Duration::from_secs(1) + Duration::from_secs(8));
            assert!(!alive(pid_from(&pidf)));
        }

        #[test]
        fn deadline_with_a_running_leader_is_a_typed_infra_timeout() {
            let started = Instant::now();
            let r = run("sleep 300", Duration::from_millis(300));
            assert!(
                matches!(r.outcome, AgentRunOutcome::TimedOut),
                "{:?}",
                r.outcome
            );
            assert!(r.outcome.is_infrastructure() && !r.outcome.success());
            assert!(started.elapsed() < Duration::from_secs(8));
        }

        #[test]
        fn flooding_writer_that_outlives_the_deadline_is_reaped() {
            let r = run(
                "yes | head -c 100000000; sleep 300",
                Duration::from_millis(500),
            );
            assert!(
                matches!(r.outcome, AgentRunOutcome::TimedOut),
                "{:?}",
                r.outcome
            );
        }

        #[test]
        fn cancellation_during_a_run_kills_the_group() {
            let cancel = Arc::new(AtomicBool::new(false));
            let c2 = cancel.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                c2.store(true, Ordering::Release);
            });
            let started = Instant::now();
            let r = run_bounded(
                &mut sh("sleep 300 & wait"),
                Duration::from_secs(60),
                &cancel,
            );
            assert!(
                matches!(r.outcome, AgentRunOutcome::Cancelled),
                "{:?}",
                r.outcome
            );
            assert!(started.elapsed() < Duration::from_secs(8));
        }

        #[test]
        fn zero_timeout_maps_to_a_finite_ceiling() {
            assert_eq!(effective_timeout(0), AGENT_CEILING);
            assert_eq!(effective_timeout(5), Duration::from_secs(5));
            assert_eq!(effective_timeout(u64::MAX), MAX_TIMEOUT);
        }

        #[test]
        fn classify_preserves_the_agent_outcome_mapping() {
            use thegn_proc::{Containment, End, GroupState, Leader, Run, Which};

            #[derive(Clone, Copy)]
            enum Want {
                Spawn,
                Reap,
                Unsettled,
                Cancelled,
                TimedOut,
                Success,
                Failure,
            }

            fn run(end: End, group: GroupState, leader: Leader) -> Run {
                Run {
                    end,
                    group,
                    leader,
                    leader_exited_first: false,
                    idle_expired: false,
                    stdout: Capture::default(),
                    stderr: Capture::default(),
                    containment: Containment::ProcessGroup,
                }
            }

            let success = std::process::ExitStatus::from_raw(0);
            let failure = std::process::ExitStatus::from_raw(256);
            let cases = [
                (
                    run(
                        End::Spawn(std::io::Error::other("spawn")),
                        GroupState::Unknown,
                        Leader::NotSpawned,
                    ),
                    Want::Spawn,
                ),
                (
                    run(
                        End::Supervise(std::io::Error::other("supervise")),
                        GroupState::Unknown,
                        Leader::Detached,
                    ),
                    Want::Reap,
                ),
                (
                    run(End::LeaderExited, GroupState::Unknown, Leader::Detached),
                    Want::Unsettled,
                ),
                (
                    run(End::LeaderExited, GroupState::Unknown, Leader::NotSpawned),
                    Want::Unsettled,
                ),
                (
                    run(
                        End::LeaderExited,
                        GroupState::Unknown,
                        Leader::ReapFailed(std::io::Error::other("reap")),
                    ),
                    Want::Reap,
                ),
                (
                    run(
                        End::Cancelled,
                        GroupState::Terminated,
                        Leader::Reaped(failure),
                    ),
                    Want::Cancelled,
                ),
                (
                    run(
                        End::TimedOut,
                        GroupState::Terminated,
                        Leader::Reaped(failure),
                    ),
                    Want::TimedOut,
                ),
                (
                    run(End::TimedOut, GroupState::Drained, Leader::Reaped(failure)),
                    Want::TimedOut,
                ),
                (
                    run(
                        End::TimedOut,
                        GroupState::Survivors,
                        Leader::Reaped(failure),
                    ),
                    Want::Unsettled,
                ),
                (
                    run(End::TimedOut, GroupState::Unknown, Leader::Reaped(failure)),
                    Want::Unsettled,
                ),
                (
                    run(
                        End::LeaderExited,
                        GroupState::Terminated,
                        Leader::Reaped(success),
                    ),
                    Want::Success,
                ),
                (
                    run(
                        End::LeaderExited,
                        GroupState::Drained,
                        Leader::Reaped(failure),
                    ),
                    Want::Failure,
                ),
                (
                    run(
                        End::OutputLimit(Which::Stdout),
                        GroupState::Terminated,
                        Leader::Reaped(failure),
                    ),
                    Want::Unsettled,
                ),
            ];

            for (run, expected) in cases {
                let actual = classify(run).outcome;
                match expected {
                    Want::Spawn => assert!(matches!(&actual, AgentRunOutcome::Spawn(_))),
                    Want::Reap => assert!(matches!(&actual, AgentRunOutcome::Reap(_))),
                    Want::Unsettled => assert!(matches!(&actual, AgentRunOutcome::Unsettled)),
                    Want::Cancelled => assert!(matches!(&actual, AgentRunOutcome::Cancelled)),
                    Want::TimedOut => assert!(matches!(&actual, AgentRunOutcome::TimedOut)),
                    Want::Success => assert!(
                        matches!(&actual, AgentRunOutcome::Exited(status) if status.success())
                    ),
                    Want::Failure => assert!(
                        matches!(&actual, AgentRunOutcome::Exited(status) if !status.success())
                    ),
                }
                if matches!(expected, Want::Unsettled) {
                    assert!(actual.is_infrastructure());
                }
            }
        }

        #[test]
        fn spawn_failure_is_typed() {
            let mut c = Command::new("/nonexistent/thegn-agent");
            let r = run_bounded(&mut c, Duration::from_secs(1), &AtomicBool::new(false));
            assert!(matches!(r.outcome, AgentRunOutcome::Spawn(_)));
        }
    }
}

/// Back-compat env for merge kinds. The legacy prompt alias is emitted only
/// when the command template uses neither `{prompt}` nor `{prompt_file}`.
#[cfg(any(unix, test))]
fn legacy_env(task: &AgentTaskRun<'_>) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if let Some(b) = task.vars.get("branch") {
        out.push(("THEGN_BRANCH", b.to_string()));
    }
    if matches!(task.kind, TaskKind::MergeConflict | TaskKind::GateFailure) {
        if prompt_env(task).is_some() {
            out.push((
                "THEGN_MERGE_PROMPT",
                thegn_core::agent_task::bound_text(task.prompt, MAX_RENDERED_COMMAND_BYTES),
            ));
        }
        if let Some(t) = task.vars.get("target") {
            out.push(("THEGN_MERGE_TARGET", t.to_string()));
        }
    }
    out
}

/// Keep rendered prose out of argv-backed command templates. When a command
/// uses neither `{prompt}` nor `{prompt_file}`, expose it under the task key.
#[cfg(any(unix, test))]
fn prompt_env<'a>(task: &'a AgentTaskRun<'_>) -> Option<(&'static str, &'a str)> {
    if uses_prompt_file(task.command_template)
        || thegn_core::agent_task::template_vars(task.command_template)
            .is_ok_and(|vars| vars.iter().any(|name| name == "prompt"))
    {
        return None;
    }
    Some(("THEGN_TASK_PROMPT", task.prompt))
}

/// Environment passed to an autonomous worker. Keep only terminal/locale/PATH
/// plumbing; the launcher itself supplies the private sandbox runtime outside
/// this environment. Git config is re-added explicitly as `/dev/null` below,
/// with credential helpers disabled.
fn credential_free_env<I>(vars: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    // The git author/committer identity is not a credential: it is the name and
    // email stamped on commits, and `credential_free_key` admits exactly it.
    let identity = [
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
    ]
    .map(String::from);
    thegn_core::util::filter_host_env(vars, &identity)
        .into_iter()
        .filter(|(key, _)| credential_free_key(key))
        .collect()
}

/// Keep allowlisted inherited environment names while preserving their original
/// values, including non-UTF-8 bytes accepted by `Command::env`.
#[cfg(unix)]
fn credential_free_env_os<I>(vars: I) -> Vec<(std::ffi::OsString, std::ffi::OsString)>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    vars.into_iter()
        .filter(|(key, _)| key.to_str().is_some_and(credential_free_key))
        .collect()
}

fn credential_free_sandbox(
    mut sb: thegn_core::config::SandboxConfig,
) -> thegn_core::config::SandboxConfig {
    // Autonomous workers use a separate profile from interactive panes:
    // user mounts, caches, setup hooks, dotfiles, and runtime sockets are all
    // content/credential channels and are removed before resolving the spec.
    sb.profile = thegn_core::config::SandboxProfile::Sealed;
    sb.file_access = thegn_core::config::FileAccess::Worktree;
    sb.devcontainer = thegn_core::config::DevcontainerMode::Off;
    sb.network = thegn_core::config::Network::None;
    sb.mounts.clear();
    sb.volumes.clear();
    sb.build = None;
    sb.volume_owners.clear();
    sb.auto_caches = false;
    sb.compiler_cache = thegn_core::config::SandboxCompilerCache::Off;
    sb.devenv = false;
    sb.inject_devshell = false;
    sb.devshell.clear();
    sb.nix_daemon = Some(false);
    sb.shell = "/bin/sh".into();
    sb.prepare.clear();
    sb.init_script.clear();
    sb.ports.clear();
    sb.gpu = None;
    sb.compose = None;
    sb.network_allow.clear();
    sb.network_block.clear();
    sb.vpn = thegn_core::config::VpnConfig::default();
    sb.home = thegn_core::config::HomeConfig::default();
    sb.home.strategy = thegn_core::config::ShellStrategy::Clean;
    sb.env_passthrough.retain(|name| credential_free_key(name));
    sb
}

fn credential_free_key(key: &str) -> bool {
    matches!(
        key,
        "PATH"
            | "TERM"
            | "COLORTERM"
            | "LANG"
            | "LANGUAGE"
            | "TZ"
            | "THEGN_SANDBOX"
            | "GIT_AUTHOR_NAME"
            | "GIT_AUTHOR_EMAIL"
            | "GIT_COMMITTER_NAME"
            | "GIT_COMMITTER_EMAIL"
    ) || (key.starts_with("LC_") && !credential_shaped(key) && !credential_locator(key))
}

fn credential_locator(key: &str) -> bool {
    matches!(
        key,
        "HOME"
            | "XDG_RUNTIME_DIR"
            | "SSH_AUTH_SOCK"
            | "GH_CONFIG_DIR"
            | "GNUPGHOME"
            | "GIT_SSH_COMMAND"
            | "GPG_TTY"
            | "GIT_CONFIG_GLOBAL"
            | "GIT_CONFIG_SYSTEM"
            | "GIT_CONFIG_NOSYSTEM"
            | "NETRC"
            | "CARGO_NETRC"
            | "DOCKER_CONFIG"
            | "KUBECONFIG"
            | "AWS_SHARED_CREDENTIALS_FILE"
            | "AWS_CONFIG_FILE"
            | "GOOGLE_APPLICATION_CREDENTIALS"
            | "AZURE_CONFIG_DIR"
            | "DBUS_SESSION_BUS_ADDRESS"
    ) || key.starts_with("DBUS_")
        || key.starts_with("XDG_RUNTIME_")
        || key.starts_with("HTTP_PROXY")
        || key.starts_with("HTTPS_PROXY")
        || key.starts_with("ALL_PROXY")
        || key.starts_with("NO_PROXY")
        || (key.starts_with("THEGN_") && key != "THEGN_SANDBOX")
}

fn credential_shaped(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    [
        "_TOKEN",
        "_SECRET",
        "_PASSWORD",
        "_PRIVATE_KEY",
        "_KEY",
        "_API_KEY",
        "_ACCESS_KEY",
        "_AUTH",
        "_CREDENTIAL",
        "_SOCK",
        "_AGENT",
    ]
    .iter()
    .any(|suffix| upper.ends_with(suffix))
        || upper == "GPG_AGENT_INFO"
        || upper.ends_with("_SOCKET")
}

/// Windows stub: the command template is composed with POSIX `sh_quote` and run
/// through `$SHELL -lc`, neither of which maps onto pwsh/cmd. Port the quoting
/// before enabling this path on Windows.
#[cfg(not(unix))]
pub(crate) fn run_outcome_cancellable(
    task: &AgentTaskRun<'_>,
    _cancel: &std::sync::atomic::AtomicBool,
) -> AgentRunVerdict {
    tracing::warn!(
        target: "thegn::agent",
        kind = %task.kind,
        "headless agent runs are not yet supported on Windows"
    );
    AgentRunVerdict::NotStarted(
        "headless agent runs are not yet supported on this platform (THE-235)".into(),
    )
}

#[cfg(all(test, unix))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptLockFault {
    Shared,
    Exclusive,
}

#[cfg(all(test, unix))]
thread_local! {
    static PROMPT_LOCK_FAULT: std::cell::Cell<Option<PromptLockFault>> = const { std::cell::Cell::new(None) };
}

#[cfg(all(test, unix))]
fn take_prompt_lock_fault(expected: PromptLockFault) -> bool {
    PROMPT_LOCK_FAULT.with(|fault| {
        if fault.get() == Some(expected) {
            fault.set(None);
            true
        } else {
            false
        }
    })
}

#[cfg(unix)]
fn lock_prompt_shared(file: std::fs::File) -> std::io::Result<std::fs::File> {
    #[cfg(all(test, unix))]
    if take_prompt_lock_fault(PromptLockFault::Shared) {
        return Err(std::io::Error::other("injected shared-lock failure"));
    }
    file.try_lock_shared().map(|()| file).map_err(Into::into)
}

#[cfg(unix)]
fn lock_prompt_exclusive(file: &std::fs::File) -> Result<(), std::fs::TryLockError> {
    #[cfg(all(test, unix))]
    if take_prompt_lock_fault(PromptLockFault::Exclusive) {
        return Err(std::fs::TryLockError::Error(std::io::Error::other(
            "injected exclusive-lock failure",
        )));
    }
    file.try_lock()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use thegn_core::store::WorkspaceStore;

    fn vars() -> TaskVars {
        TaskVars::new()
            .set("branch", "tg/fix")
            .set("target", "main")
    }

    fn task<'a>(kind: TaskKind, vars: &'a TaskVars) -> AgentTaskRun<'a> {
        AgentTaskRun {
            kind,
            worktree: "/w/fix",
            prompt: "fix it",
            command_template: "claude -p {prompt}",
            vars,
            timeout_secs: 0,
            sandbox: None,
            credential_free: false,
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_outcome_reports_a_missing_command_as_not_started() {
        let worktree = tempfile::tempdir().unwrap();
        let vars = vars();
        let missing = AgentTaskRun {
            worktree: worktree.path().to_str().unwrap(),
            command_template: "thegn-no-such-agent-b62",
            ..task(TaskKind::MergeConflict, &vars)
        };
        assert!(matches!(
            run_outcome(&missing),
            AgentRunVerdict::NotStarted(_)
        ));

        let nonzero = AgentTaskRun {
            command_template: "exit 3",
            ..missing
        };
        assert_eq!(run_outcome(&nonzero), AgentRunVerdict::Exited(Some(3)));
        let successful = AgentTaskRun {
            command_template: "true",
            ..nonzero
        };
        assert_eq!(run_outcome(&successful), AgentRunVerdict::Exited(Some(0)));
    }

    fn sandbox_spec() -> thegn_core::sandbox::SandboxSpec {
        thegn_core::sandbox::SandboxSpec {
            backend: thegn_core::sandbox::Backend::Bwrap,
            worktree: std::path::PathBuf::from("/repo"),
            file_access: thegn_core::config::FileAccess::Worktree,
            name: "agent-preflight-test".into(),
            ..thegn_core::sandbox::SandboxSpec::default()
        }
    }

    #[test]
    fn required_gate_profile_does_not_change_the_normal_sandbox_default() {
        let full = thegn_core::config::Config::default();
        let gate = require_sandbox_profile(
            full.sandbox.clone(),
            Some(thegn_core::config::SandboxProfile::Sealed),
        );

        assert_eq!(gate.profile, thegn_core::config::SandboxProfile::Sealed);
        assert_eq!(
            full.sandbox.profile,
            thegn_core::config::SandboxProfile::Hardened
        );
    }

    #[test]
    fn queue_agent_sandbox_honours_a_repo_network_none_overlay() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(
            repo.path().join(".thegn.toml"),
            "[sandbox]\nnetwork = \"none\"\n",
        )
        .unwrap();
        let full: thegn_core::config::Config = toml::from_str(
            r#"
                [sandbox]
                enabled = true
                backend = "none"
                network = "nat"
                profile = "standard"
            "#,
        )
        .unwrap();

        let effective = effective_agent_sandbox_at(&full, repo.path(), repo.path()).unwrap();
        assert_eq!(effective.network, thegn_core::config::Network::None);
        let dispatch = agent_floor_gate_with_effective(
            &full,
            repo.path().to_str().unwrap(),
            thegn_core::config::IsolationFloor::Off,
            thegn_core::config::OnFloorMiss::Degrade,
            Ok(effective),
        );
        assert!(matches!(
            dispatch,
            AgentDispatch::InfraHold(reason) if reason.contains("requires a sandbox that hides $HOME")
        ));
    }

    #[test]
    fn uncontained_queue_agent_holds_when_zone_membership_is_unreadable() {
        use thegn_core::store::{WorkspaceStore, ZoneStore};

        let state = crate::testenv::IsolatedState::new();
        let worktree = std::env::current_dir().unwrap();
        let worktree_s = worktree.to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("agent/wt", &worktree_s, &worktree_s, "tg/wt", None, None)
            .unwrap();
        db.set_worktree_env(&worktree_s, "missing-env").unwrap();
        db.create_zone("corp", 0).unwrap();
        drop(db);
        rusqlite::Connection::open(state.state_home().join("thegn/thegn.db"))
            .unwrap()
            .execute_batch("ALTER TABLE zones RENAME TO zones_unreadable;")
            .unwrap();

        let full = thegn_core::config::Config {
            zone: std::collections::BTreeMap::from([(
                "corp".into(),
                thegn_core::zone::ZoneConfig::default(),
            )]),
            ..Default::default()
        };
        let dispatch = agent_floor_gate_with_profile(
            &full,
            &worktree_s,
            false,
            thegn_core::config::IsolationFloor::Off,
            thegn_core::config::OnFloorMiss::Degrade,
            None,
        );
        assert!(
            matches!(dispatch, AgentDispatch::InfraHold(reason) if reason.contains("zone membership")),
            "dispatch must be an InfraHold naming zone membership"
        );
    }

    #[test]
    fn queue_agent_holds_for_conflicting_repo_overlay_formats() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        let toml_path = repo.path().join(".thegn.toml");
        let yaml_path = repo.path().join(".thegn.yaml");
        std::fs::write(&toml_path, "[sandbox]\nnetwork = \"none\"\n").unwrap();
        std::fs::write(&yaml_path, "sandbox:\n  network: none\n").unwrap();
        let full = thegn_core::config::Config::default();

        let effective = effective_agent_sandbox_at(&full, repo.path(), repo.path());
        let dispatch = agent_floor_gate_with_effective(
            &full,
            repo.path().to_str().unwrap(),
            thegn_core::config::IsolationFloor::Off,
            thegn_core::config::OnFloorMiss::Degrade,
            effective,
        );
        assert!(matches!(dispatch, AgentDispatch::InfraHold(reason)
            if reason.contains(&toml_path.display().to_string())
                && reason.contains(&yaml_path.display().to_string())));
    }

    #[test]
    fn queue_fixer_git_exception_uses_trusted_config_and_keeps_repo_network_policy() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(
            repo.path().join(".thegn.toml"),
            "[sandbox]\nnetwork = \"none\"\n",
        )
        .unwrap();
        let full: thegn_core::config::Config = toml::from_str(
            r#"
                [sandbox]
                enabled = true
                backend = "none"
                network = "nat"
                [sandbox.git]
                mode = "commit-only"
                credential = "deploy-key"
                deploy_key = "~/.ssh/id_ed25519"
            "#,
        )
        .unwrap();

        let effective = effective_queue_fixer_sandbox_at(&full, repo.path(), repo.path()).unwrap();

        assert_eq!(effective.network, thegn_core::config::Network::None);
        assert_eq!(effective.git.mode, thegn_core::config::SandboxGitMode::Full);
        assert_eq!(
            effective.git.credential,
            thegn_core::config::GitCredential::None
        );
        assert!(effective.git.deploy_key.is_empty());
    }

    #[test]
    fn remote_global_default_env_holds_the_queue_agent() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        // The global default selects `x`; the repo hint is redundant here.
        std::fs::write(repo.path().join(".thegn.toml"), "env = \"x\"\n").unwrap();
        let full: thegn_core::config::Config = toml::from_str(
            r#"
                [sandbox]
                default_env = "x"
                [env.x]
                placement = "ssh"
            "#,
        )
        .unwrap();

        let effective = effective_agent_sandbox_at(&full, repo.path(), repo.path());
        let dispatch = agent_floor_gate_with_effective(
            &full,
            repo.path().to_str().unwrap(),
            thegn_core::config::IsolationFloor::Off,
            thegn_core::config::OnFloorMiss::Degrade,
            effective,
        );
        assert!(
            matches!(dispatch, AgentDispatch::InfraHold(reason) if reason.contains("effective env `x` is remote/unresolved"))
        );
    }

    #[test]
    fn global_sealed_profile_holds_when_effective_env_disables_backend() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        let full: thegn_core::config::Config = toml::from_str(
            r#"
                [sandbox]
                enabled = true
                backend = "none"
                profile = "sealed"
                isolation_floor = "off"
                default_env = "x"
                [env.x.sandbox]
                backend = "none"
                profile = "open"
            "#,
        )
        .unwrap();
        let effective = effective_agent_sandbox_at(&full, repo.path(), repo.path()).unwrap();
        assert_eq!(effective.profile, thegn_core::config::SandboxProfile::Open);
        assert_eq!(effective.backend, thegn_core::config::SandboxBackend::None);

        let dispatch = agent_floor_gate_with_effective(
            &full,
            repo.path().to_str().unwrap(),
            thegn_core::config::IsolationFloor::Off,
            thegn_core::config::OnFloorMiss::Degrade,
            Ok(effective),
        );
        assert!(
            matches!(dispatch, AgentDispatch::InfraHold(reason) if reason.contains("profile `sealed` requires a sandbox that hides $HOME"))
        );
    }

    #[test]
    fn malformed_repo_overlay_holds_the_queue_agent() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        let overlay = repo.path().join(".thegn.toml");
        std::fs::write(&overlay, "[sandbox\nnetwork = \"none\"\n").unwrap();
        let full: thegn_core::config::Config = toml::from_str(
            r#"
                [sandbox]
                enabled = true
                network = "nat"
            "#,
        )
        .unwrap();

        let effective = effective_agent_sandbox_at(&full, repo.path(), repo.path());
        assert!(
            matches!(&effective, Err(reason) if reason.contains("refusing to run the queued agent") && reason.contains(".thegn.toml"))
        );
        let dispatch = agent_floor_gate_with_effective(
            &full,
            repo.path().to_str().unwrap(),
            thegn_core::config::IsolationFloor::Off,
            thegn_core::config::OnFloorMiss::Degrade,
            effective,
        );
        assert!(
            matches!(dispatch, AgentDispatch::InfraHold(reason) if reason.contains(".thegn.toml"))
        );
    }

    #[test]
    fn oversized_high_priority_repo_overlay_holds_queue_agent_with_lower_candidate() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        let mut body = String::from("[sandbox\n");
        body.push_str(&format!(
            "#{}\n",
            "x".repeat(thegn_core::config_budget::MAX_SOURCE_BYTES)
        ));
        std::fs::write(repo.path().join(".thegn.toml"), body).unwrap();
        std::fs::write(repo.path().join(".thegn.json"), "{}").unwrap();
        let full = thegn_core::config::Config::default();

        let effective = effective_agent_sandbox_at(&full, repo.path(), repo.path());
        assert!(matches!(effective, Err(reason) if reason.contains(".thegn.toml")));
    }

    #[test]
    fn stricter_of_global_and_effective_floor_wins() {
        use thegn_core::sandbox_floor::AgentGate;

        assert!(matches!(
            stricter_agent_gate(AgentGate::Run, AgentGate::InfraHold("effective".into())),
            AgentGate::InfraHold(reason) if reason == "effective"
        ));
        assert!(matches!(
            stricter_agent_gate(AgentGate::InfraHold("global".into()), AgentGate::Run),
            AgentGate::InfraHold(reason) if reason == "global"
        ));
        assert!(matches!(
            stricter_agent_gate(
                AgentGate::RunDegraded("global".into()),
                AgentGate::RunDegraded("effective".into())
            ),
            AgentGate::RunDegraded(reason) if reason == "global"
        ));
    }

    #[test]
    fn compose_open_class_is_refused_or_degraded_by_the_queue_floor_policy() {
        use thegn_core::sandbox_floor::{AgentGate, queue_agent_gate};

        let spec = thegn_core::sandbox::SandboxSpec {
            compose: Some("compose.yml".into()),
            ..thegn_core::sandbox::SandboxSpec::default()
        };
        let effective = thegn_core::sandbox_compose::compose_admission_isolation(&spec);
        assert_eq!(
            effective,
            thegn_core::capabilities::IsolationClass::HostProcess
        );
        let fail = thegn_core::config::SandboxConfig::default();
        assert!(matches!(
            queue_agent_gate(
                &fail,
                thegn_core::config::IsolationFloor::SharedKernel,
                thegn_core::config::OnFloorMiss::Fail,
                Some(effective),
                effective,
            ),
            AgentGate::InfraHold(_)
        ));
        // The default [sandbox] floor is inherited and would still hold, so
        // the degrade case opts the sandbox floor out explicitly.
        let degrade = thegn_core::config::SandboxConfig {
            isolation_floor: Some(thegn_core::config::IsolationFloor::Off),
            ..thegn_core::config::SandboxConfig::default()
        };
        assert!(matches!(
            queue_agent_gate(
                &degrade,
                thegn_core::config::IsolationFloor::SharedKernel,
                thegn_core::config::OnFloorMiss::Degrade,
                Some(effective),
                effective,
            ),
            AgentGate::RunDegraded(_)
        ));
    }

    #[test]
    fn uncontained_queue_agent_is_held_under_the_default_floor() {
        let _state = crate::testenv::IsolatedState::new();
        let fixture = git_control_fixture();
        let worktree = fixture.worktree.to_string_lossy().into_owned();
        assert!(matches!(
            uncontained_agent_gate(
                &thegn_core::config::SandboxConfig {
                    profile: thegn_core::config::SandboxProfile::Hardened,
                    ..thegn_core::config::SandboxConfig::default()
                },
                None,
                true,
            ),
            AgentDispatch::InfraHold(reason)
                if reason.contains("shared-kernel")
                    && reason.contains("isolation_floor = \"off\"")
        ));
        assert!(matches!(
            agent_floor_gate(
                &thegn_core::config::Config::default(),
                &worktree,
                false,
                thegn_core::config::IsolationFloor::Off,
                thegn_core::config::OnFloorMiss::Degrade,
            ),
            AgentDispatch::InfraHold(_)
        ));
    }

    #[test]
    fn uncontained_queue_agent_runs_a_global_sealed_remote_env_unless_the_pin_is_sealed() {
        use thegn_core::config::{EnvConfig, EnvSshConfig, PlacementMode, RemoteTransport};

        let _state = crate::testenv::IsolatedState::new();
        let fixture = git_control_fixture();
        let worktree = fixture
            .worktree
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("repo/wt", &worktree, &worktree, "tg/feat", None, None)
            .unwrap();
        db.set_worktree_env(&worktree, "queuebox").unwrap();
        drop(db);

        let mut full = thegn_core::config::Config::default();
        full.sandbox.profile = thegn_core::config::SandboxProfile::Sealed;
        full.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
        full.env = std::collections::BTreeMap::from([(
            "queuebox".into(),
            EnvConfig {
                placement: PlacementMode::Ssh,
                ssh: EnvSshConfig {
                    host: "queue-remote.test".into(),
                    transport: RemoteTransport::Ssh,
                    ..EnvSshConfig::default()
                },
                ..EnvConfig::default()
            },
        )]);

        // No pin: the env is remote, so the global sealed profile cannot be
        // attributed to this worktree — the off floor runs the agent, exactly
        // like a pane launch would.
        assert!(matches!(
            agent_floor_gate(
                &full,
                &worktree,
                false,
                thegn_core::config::IsolationFloor::Off,
                thegn_core::config::OnFloorMiss::Fail,
            ),
            AgentDispatch::RunDegraded(None, warning) if warning.contains("explicitly opted out")
        ));

        // A sealed PIN refuses the uncontained dispatch, regardless of floor.
        thegn_core::db::Db::open()
            .unwrap()
            .set_worktree_sandbox_profile(
                &worktree,
                Some(thegn_core::config::SandboxProfile::Sealed),
            )
            .unwrap();
        assert!(matches!(
            agent_floor_gate(
                &full,
                &worktree,
                false,
                thegn_core::config::IsolationFloor::Off,
                thegn_core::config::OnFloorMiss::Fail,
            ),
            AgentDispatch::InfraHold(reason)
                if reason.contains("sealed worktree cannot run its queue agent on the host")
        ));
    }

    #[test]
    fn sandbox_profile_queue_agent_resolves_the_worktree_pin() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree(
            "repo/wt",
            &repo.path().to_string_lossy(),
            &repo.path().to_string_lossy(),
            "topic",
            None,
            None,
        )
        .unwrap();
        db.set_worktree_sandbox_profile(
            &repo.path().to_string_lossy(),
            Some(thegn_core::config::SandboxProfile::Sealed),
        )
        .unwrap();
        let sandbox = effective_agent_sandbox_at(
            &thegn_core::config::Config::default(),
            repo.path(),
            repo.path(),
        )
        .unwrap();
        assert_eq!(sandbox.profile, thegn_core::config::SandboxProfile::Sealed);
    }

    #[test]
    fn sandbox_profile_sealed_worktree_holds_an_uncontained_queue_agent() {
        let sealed = thegn_core::config::SandboxConfig {
            profile: thegn_core::config::SandboxProfile::Sealed,
            isolation_floor: Some(thegn_core::config::IsolationFloor::Off),
            ..thegn_core::config::SandboxConfig::default()
        };
        assert!(matches!(
            uncontained_agent_gate(&sealed, None, true),
            AgentDispatch::InfraHold(reason)
                if reason.contains("sealed worktree cannot run its queue agent on the host") && reason.contains("thegn sandbox profile set standard")
        ));
    }

    #[test]
    fn uncontained_queue_agent_degrades_under_an_explicit_degrade_floor() {
        let _state = crate::testenv::IsolatedState::new();
        let fixture = git_control_fixture();
        let worktree = fixture.worktree.to_string_lossy().into_owned();
        let sandbox = thegn_core::config::SandboxConfig {
            isolation_floor: Some(thegn_core::config::IsolationFloor::SharedKernel),
            on_floor_miss: thegn_core::config::OnFloorMiss::Degrade,
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..thegn_core::config::SandboxConfig::default()
        };
        assert!(matches!(
            uncontained_agent_gate(&sandbox, None, true),
            AgentDispatch::RunDegraded(None, warning) if warning.contains("uncontained")
        ));
        let full = thegn_core::config::Config {
            sandbox,
            ..thegn_core::config::Config::default()
        };
        assert!(matches!(
            agent_floor_gate(
                &full,
                &worktree,
                false,
                thegn_core::config::IsolationFloor::Off,
                thegn_core::config::OnFloorMiss::Fail,
            ),
            AgentDispatch::RunDegraded(None, warning) if warning.contains("uncontained")
        ));
    }

    #[test]
    fn uncontained_queue_agent_runs_when_the_floor_is_off() {
        let _state = crate::testenv::IsolatedState::new();
        let fixture = git_control_fixture();
        let worktree = fixture.worktree.to_string_lossy().into_owned();
        let explicit_off = thegn_core::config::SandboxConfig {
            isolation_floor: Some(thegn_core::config::IsolationFloor::Off),
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..thegn_core::config::SandboxConfig::default()
        };
        assert!(matches!(
            uncontained_agent_gate(&explicit_off, None, true),
            AgentDispatch::RunDegraded(None, warning) if warning.contains("explicitly opted out")
        ));
        let full = thegn_core::config::Config {
            sandbox: explicit_off,
            ..thegn_core::config::Config::default()
        };
        assert!(matches!(
            agent_floor_gate(
                &full,
                &worktree,
                false,
                thegn_core::config::IsolationFloor::SharedKernel,
                thegn_core::config::OnFloorMiss::Fail,
            ),
            AgentDispatch::RunDegraded(None, warning) if warning.contains("explicitly opted out")
        ));
        let disabled = thegn_core::config::SandboxConfig {
            enabled: false,
            // A disabled sandbox is only a deliberate host choice under the
            // compatibility profile; `sealed` (the default) refuses the host.
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..thegn_core::config::SandboxConfig::default()
        };
        assert!(matches!(
            uncontained_agent_gate(&disabled, None, true),
            AgentDispatch::RunDegraded(None, warning) if warning.contains("explicitly opted out")
        ));
        let full = thegn_core::config::Config {
            sandbox: disabled,
            ..thegn_core::config::Config::default()
        };
        assert!(matches!(
            agent_floor_gate(
                &full,
                &worktree,
                false,
                thegn_core::config::IsolationFloor::SharedKernel,
                thegn_core::config::OnFloorMiss::Fail,
            ),
            AgentDispatch::RunDegraded(None, warning) if warning.contains("explicitly opted out")
        ));
        let host_backend = thegn_core::config::SandboxConfig {
            backend: thegn_core::config::SandboxBackend::None,
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..thegn_core::config::SandboxConfig::default()
        };
        assert!(matches!(
            uncontained_agent_gate(&host_backend, None, true),
            AgentDispatch::RunDegraded(None, warning) if warning.contains("explicitly opted out")
        ));
    }

    #[test]
    fn queue_agent_spec_uses_thegn_owned_container_name() {
        let _state = crate::testenv::IsolatedState::new();
        let spec = scope_agent_spec(sandbox_spec(), "/wt/api");
        assert!(spec.name.starts_with(thegn_core::sandbox::CONTAINER_PREFIX));
        assert_eq!(
            spec.name,
            thegn_core::sandbox::container_name_for_path_with_profile(
                std::path::Path::new("/wt/api"),
                Some("queue-agent")
            )
        );
    }

    #[test]
    fn queue_agent_specs_keep_same_basename_worktrees_distinct_and_live() {
        let _state = crate::testenv::IsolatedState::new();
        let a = scope_agent_spec(sandbox_spec(), "/wt/a/api");
        let b = scope_agent_spec(sandbox_spec(), "/wt/b/api");
        assert_ne!(a.name, b.name);
        assert!(thegn_core::sandbox::identify_orphans(&["/wt/a/api".into()], &[a.name]).is_empty());
    }

    #[test]
    fn provisioning_leaves_host_dispatch_unchanged() {
        let calls = Cell::new(0);
        let dispatch = provision_dispatch(AgentDispatch::Run(None), &|_| {
            calls.set(calls.get() + 1);
            Ok(None)
        });
        assert!(matches!(dispatch, AgentDispatch::Run(None)));
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn provisioning_failure_holds_the_named_sandbox() {
        let spec = sandbox_spec();
        let name = spec.name.clone();
        let dispatch = provision_dispatch(AgentDispatch::Run(Some(spec)), &|_| {
            Err("exec probe failed: boom".into())
        });
        match dispatch {
            AgentDispatch::InfraHold(reason) => {
                assert!(reason.contains(&name));
                assert!(reason.contains("boom"));
            }
            _ => panic!("provisioning failure must hold dispatch"),
        }
    }

    #[test]
    fn successful_provisioning_preserves_degraded_warning() {
        let spec = sandbox_spec();
        let calls = Cell::new(0);
        let dispatch =
            provision_dispatch(AgentDispatch::RunDegraded(Some(spec), "w".into()), &|_| {
                calls.set(calls.get() + 1);
                Ok(None)
            });
        assert!(matches!(dispatch, AgentDispatch::RunDegraded(Some(_), warning) if warning == "w"));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn vpn_request_holds_without_provisioning() {
        let mut spec = sandbox_spec();
        let vpn_config = thegn_core::config::VpnConfig {
            provider: thegn_core::config::VpnProviderKind::Tailscale,
            ..Default::default()
        };
        spec.vpn = thegn_core::sandbox::build_vpn_spec(
            &vpn_config,
            &spec.name,
            thegn_core::config::SandboxProfile::Hardened,
        );
        assert!(spec.vpn.is_some());
        let calls = Cell::new(0);
        let dispatch = provision_dispatch(AgentDispatch::Run(Some(spec)), &|_| {
            calls.set(calls.get() + 1);
            Ok(None)
        });
        assert!(matches!(dispatch, AgentDispatch::InfraHold(reason) if reason.contains("VPN")));
        assert_eq!(calls.get(), 0);
    }

    fn worker_spec(mounts: Vec<thegn_core::sandbox::Mount>) -> thegn_core::sandbox::SandboxSpec {
        let mut spec = sandbox_spec();
        spec.worktree = std::path::PathBuf::from("/work/tree");
        spec.mounts = mounts;
        spec
    }

    fn rw(dest: &str, ro: bool) -> thegn_core::sandbox::Mount {
        thegn_core::sandbox::Mount {
            host: dest.into(),
            dest: dest.into(),
            ro,
            cache: false,
        }
    }

    #[test]
    fn queue_git_common_dir_preserves_main_and_normalizes_linked_worktree() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let worktree = root.path().join("worktree");
        let gitdir = repo.join(".git/worktrees/worktree");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::create_dir(&worktree).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();

        let main_common = queue_git_common_dir(&repo).expect("main checkout has a common dir");
        assert_eq!(
            main_common,
            std::fs::canonicalize(repo.join(".git")).unwrap()
        );
        let common = queue_git_common_dir(&worktree).expect("linked worktree has a common dir");
        assert!(
            !common
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir)),
            "common dir retained a parent component: {}",
            common.display()
        );
        assert_eq!(common, std::fs::canonicalize(repo.join(".git")).unwrap());
    }

    #[test]
    fn queue_worker_hold_passes_a_writable_worktree_and_git_dir() {
        let spec = worker_spec(vec![rw("/work/tree", false), rw("/git/common", false)]);
        assert_eq!(
            queue_worker_hold(&spec, Some(std::path::Path::new("/git/common"))),
            None
        );
    }

    #[test]
    fn queue_worker_hold_reports_a_read_only_git_dir() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let spec = worker_spec(vec![rw("/work/tree", false), rw("/git/common", true)]);
        let reason = queue_worker_hold(&spec, Some(std::path::Path::new("/git/common"))).unwrap();
        assert!(reason.contains("cannot-write-git-metadata"));
        assert!(reason.contains("bwrap"));
    }

    #[test]
    fn queue_worker_hold_reports_a_read_only_worktree() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let spec = worker_spec(vec![rw("/work/tree", true)]);
        let reason = queue_worker_hold(&spec, None).unwrap();
        assert!(reason.contains("cannot-write-worktree"));
    }

    #[test]
    fn queue_worker_hold_ignores_a_main_checkout_git_dir() {
        let spec = worker_spec(vec![rw("/work/tree", false)]);
        assert_eq!(queue_worker_hold(&spec, None), None);
    }

    #[test]
    fn queue_worker_hold_never_holds_an_unsupported_backend() {
        let spec = thegn_core::sandbox::SandboxSpec {
            backend: thegn_core::sandbox::Backend::Systemd,
            ..worker_spec(vec![rw("/work/tree", true)])
        };
        assert_eq!(queue_worker_hold(&spec, None), None);
    }

    #[test]
    fn queue_worker_hold_converts_runnable_dispatches_to_infra_holds() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let plain = hold_unready_worker(AgentDispatch::Run(Some(worker_spec(vec![rw(
            "/work/tree",
            true,
        )]))));
        assert!(
            matches!(plain, AgentDispatch::InfraHold(reason) if reason.contains("queue agent held"))
        );

        let degraded = hold_unready_worker(AgentDispatch::RunDegraded(
            Some(worker_spec(vec![rw("/work/tree", true)])),
            "warning".into(),
        ));
        assert!(
            matches!(degraded, AgentDispatch::InfraHold(reason) if reason.contains("queue agent held"))
        );
    }

    #[test]
    fn queue_worker_hold_passes_host_dispatch_and_existing_holds_through() {
        assert!(matches!(
            hold_unready_worker(AgentDispatch::Run(None)),
            AgentDispatch::Run(None)
        ));
        assert!(matches!(
            hold_unready_worker(AgentDispatch::RunDegraded(None, "warning".into())),
            AgentDispatch::RunDegraded(None, warning) if warning == "warning"
        ));
        assert!(matches!(
            hold_unready_worker(AgentDispatch::InfraHold("existing".into())),
            AgentDispatch::InfraHold(reason) if reason == "existing"
        ));
    }

    #[test]
    fn merge_kinds_keep_their_legacy_env_vars() {
        let v = vars();
        for kind in [TaskKind::MergeConflict, TaskKind::GateFailure] {
            let env = legacy_env(&task(kind, &v));
            assert!(env.iter().all(|(k, _)| *k != "THEGN_MERGE_PROMPT"));
            assert_eq!(prompt_env(&task(kind, &v)), None);
            assert_eq!(
                env.iter()
                    .find(|(k, _)| *k == "THEGN_MERGE_TARGET")
                    .map(|(_, v)| v.as_str()),
                Some("main")
            );
            assert_eq!(
                env.iter()
                    .find(|(k, _)| *k == "THEGN_BRANCH")
                    .map(|(_, v)| v.as_str()),
                Some("tg/fix")
            );
        }
    }

    #[test]
    fn a_task_without_a_target_omits_the_target_var() {
        let v = TaskVars::new().set("branch", "tg/fix");
        let env = legacy_env(&task(TaskKind::MergeConflict, &v));
        assert!(env.iter().all(|(k, _)| *k != "THEGN_MERGE_TARGET"));
    }

    #[test]
    fn prompt_uses_command_or_environment_and_keeps_legacy_merge_alias() {
        let v = vars();
        let command_task = task(TaskKind::MergeConflict, &v);
        assert_eq!(prompt_env(&command_task), None);
        assert!(
            legacy_env(&command_task)
                .iter()
                .all(|(key, _)| *key != "THEGN_MERGE_PROMPT")
        );

        let mut env_task = task(TaskKind::MergeConflict, &v);
        env_task.command_template = "agent --noninteractive";
        assert_eq!(prompt_env(&env_task), Some(("THEGN_TASK_PROMPT", "fix it")));
        assert_eq!(
            legacy_env(&env_task)
                .iter()
                .find(|(key, _)| *key == "THEGN_MERGE_PROMPT")
                .map(|(_, value)| value.as_str()),
            Some("fix it")
        );
    }

    #[test]
    fn prompt_file_template_keeps_the_prompt_out_of_the_environment() {
        let v = vars();
        let t = AgentTaskRun {
            command_template: "agent --prompt-file {prompt_file}",
            ..task(TaskKind::MergeConflict, &v)
        };
        assert_eq!(prompt_env(&t), None);
        let env = legacy_env(&t);
        assert!(env.iter().all(|(key, _)| *key != "THEGN_MERGE_PROMPT"));
        assert!(env.iter().any(|(key, _)| *key == "THEGN_BRANCH"));
    }

    #[cfg(unix)]
    #[test]
    fn prompt_file_is_owner_only_and_removed_after_the_run() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        let prompt = "SECRET-PROMPT-b63";
        let v = vars();
        let t = AgentTaskRun {
            worktree: worktree.path().to_str().unwrap(),
            prompt,
            command_template: "cat {prompt_file} > got && find {prompt_file} -perm 600 -print > mode && echo {prompt_file} > path && env > envdump",
            ..task(TaskKind::MergeConflict, &v)
        };

        assert_eq!(run_outcome(&t), AgentRunVerdict::Exited(Some(0)));
        assert_eq!(
            std::fs::read_to_string(worktree.path().join("got")).unwrap(),
            prompt
        );
        assert!(
            !std::fs::read_to_string(worktree.path().join("mode"))
                .unwrap()
                .trim()
                .is_empty()
        );
        let path = std::fs::read_to_string(worktree.path().join("path")).unwrap();
        assert!(!std::path::Path::new(path.trim()).exists());
        let task_dir = worktree.path().join(".git/thegn-task");
        let metadata = std::fs::symlink_metadata(&task_dir).unwrap();
        assert!(metadata.is_dir());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::read_dir(task_dir).unwrap().count(), 0);
        let env = std::fs::read_to_string(worktree.path().join("envdump")).unwrap();
        assert!(!env.contains(prompt));
        assert!(!env.contains("THEGN_TASK_PROMPT"));
        assert!(!env.contains("THEGN_MERGE_PROMPT"));
    }

    #[cfg(unix)]
    #[test]
    fn prompt_file_creation_stays_anchored_if_task_directory_is_swapped() {
        use std::os::unix::fs::symlink;

        let worktree = tempfile::tempdir().unwrap();
        let git_dir = worktree.path().join(".git");
        std::fs::create_dir(&git_dir).unwrap();
        let directory = prompt_file_dir(worktree.path().to_str().unwrap(), None).unwrap();
        let pinned_path = directory.path().to_path_buf();
        let moved_path = git_dir.join("thegn-task-original");
        let target = tempfile::tempdir().unwrap();

        std::fs::rename(&pinned_path, &moved_path).unwrap();
        symlink(target.path(), &pinned_path).unwrap();
        let file = write_prompt_file(directory, "PINNED-PROMPT").unwrap();

        assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&moved_path).unwrap().count(), 1);
        assert_eq!(
            std::fs::read(moved_path.join(file.name.as_deref().unwrap())).unwrap(),
            b"PINNED-PROMPT"
        );
        drop(file);
        assert_eq!(std::fs::read_dir(&moved_path).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn prompt_file_lives_exactly_as_long_as_its_holder() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        let directory = prompt_file_dir(worktree.path().to_str().unwrap(), None).unwrap();
        let file = write_prompt_file(directory, "HELD-PROMPT").unwrap();
        let path = file.path().to_path_buf();
        assert_eq!(std::fs::read(&path).unwrap(), b"HELD-PROMPT");
        drop(file);
        assert!(!path.exists(), "dropping the holder removes the file");
    }

    /// THE-3302: a daemon session holds its prompt file for its whole life,
    /// which can exceed `bounded::MAX_TIMEOUT`; the age sweep must not remove
    /// it while it is held, and must once the holder is gone (crash-left).
    #[cfg(unix)]
    #[test]
    fn prompt_file_sweep_keeps_an_aged_file_whose_holder_is_alive() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        let held = write_session_prompt_file(worktree.path().to_str().unwrap(), "LIVE").unwrap();
        let path = held.path().to_path_buf();
        let aged = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(aged)
            .unwrap();

        // The next prepare in the same worktree sweeps; the live file stays.
        let _directory = prompt_file_dir(worktree.path().to_str().unwrap(), None).unwrap();
        assert!(
            path.exists(),
            "a held prompt file must survive the age sweep"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"LIVE");

        drop(held);
        assert!(!path.exists(), "dropping the guard removes its own file");
    }

    /// THE-3302: `run_command_bounded` runs a plain host command (a headless
    /// Lead turn), with no container engine in front of it, so an exit 125 is
    /// the command's own exit, never "sandbox engine refused".
    #[cfg(unix)]
    #[test]
    fn run_command_bounded_reports_exit_125_as_the_commands_own() {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "exit 125"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let cancel = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(
            run_command_bounded(&mut cmd, 30, &cancel),
            Err("exited 125".to_string())
        );
    }

    #[test]
    fn agent_payload_budget_table() {
        assert!(check_agent_payload(&"x".repeat(MAX_AGENT_PAYLOAD_BYTES)).is_ok());
        let error = check_agent_payload(&"x".repeat(MAX_AGENT_PAYLOAD_BYTES + 1)).unwrap_err();
        assert!(
            error.contains(&format!(
                "{} bytes, over the {} byte payload limit",
                MAX_AGENT_PAYLOAD_BYTES + 1,
                MAX_AGENT_PAYLOAD_BYTES
            )),
            "got {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn oversized_prompt_file_payload_is_not_started_and_writes_nothing() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        let prompt = "x".repeat(2 * 1024 * 1024);
        let v = vars();
        let t = AgentTaskRun {
            worktree: worktree.path().to_str().unwrap(),
            prompt: &prompt,
            command_template: "cat {prompt_file} > got",
            ..task(TaskKind::MergeConflict, &v)
        };
        match run_outcome(&t) {
            AgentRunVerdict::NotStarted(reason) => {
                assert!(reason.contains("byte payload limit"), "got {reason}")
            }
            other => panic!("a 2 MiB prompt file must not start: {other:?}"),
        }
        assert!(!worktree.path().join("got").exists());
        assert!(!worktree.path().join(".git/thegn-task").exists());
    }

    #[cfg(unix)]
    #[test]
    fn session_prompt_file_refuses_an_oversized_payload() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        let prompt = "x".repeat(2 * 1024 * 1024);
        assert!(write_session_prompt_file(worktree.path().to_str().unwrap(), &prompt).is_err());
        assert!(!worktree.path().join(".git/thegn-task").exists());
    }

    #[cfg(unix)]
    #[test]
    fn prompt_file_sweep_removes_an_aged_prompt_file_on_next_prepare() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        let directory = prompt_file_dir(worktree.path().to_str().unwrap(), None).unwrap();
        let (name, path) = directory
            .create_owner_only_temp_with_prefix("prompt-lease-", b"OLD-PROMPT")
            .unwrap();
        let (legacy_name, legacy_path) = directory.create_owner_only_temp(b"LEGACY").unwrap();
        drop(directory);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60))
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&legacy_path)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60))
            .unwrap();

        let _directory = prompt_file_dir(worktree.path().to_str().unwrap(), None).unwrap();
        assert!(
            !path.exists(),
            "stale lease-managed prompt file should be removed on prepare"
        );
        assert!(name.starts_with("prompt-lease-"));
        assert!(legacy_name.starts_with("prompt-"));
        assert!(legacy_path.exists(), "pre-lease names remain protected");
    }

    #[cfg(unix)]
    #[test]
    fn prompt_file_sweep_keeps_candidate_when_exclusive_probe_errors() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        let directory = prompt_file_dir(worktree.path().to_str().unwrap(), None).unwrap();
        let (_name, path) = directory
            .create_owner_only_temp_with_prefix("prompt-lease-", b"PROTECTED")
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60))
            .unwrap();
        PROMPT_LOCK_FAULT.with(|fault| fault.set(Some(PromptLockFault::Exclusive)));

        assert_eq!(
            sweep_stale_prompt_files(
                &directory,
                std::time::SystemTime::now(),
                bounded::MAX_TIMEOUT,
            ),
            0
        );
        assert!(
            path.exists(),
            "an inconclusive writable lock probe must keep the file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prompt_file_launch_refuses_when_shared_lease_lock_fails() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        PROMPT_LOCK_FAULT.with(|fault| fault.set(Some(PromptLockFault::Shared)));

        assert!(write_session_prompt_file(worktree.path().to_str().unwrap(), "PROMPT").is_err());
        let task_dir = worktree.path().join(".git/thegn-task");
        assert_eq!(std::fs::read_dir(task_dir).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn prompt_file_sweep_keeps_fresh_files_symlinks_and_other_names() {
        use std::os::unix::fs::symlink;

        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        let directory = prompt_file_dir(worktree.path().to_str().unwrap(), None).unwrap();
        let (fresh_name, fresh_path) = directory
            .create_owner_only_temp_with_prefix("prompt-lease-", b"FRESH")
            .unwrap();
        let notes_path = directory.path().join("notes.txt");
        std::fs::write(&notes_path, b"KEEP").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&notes_path)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60))
            .unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let target_path = target_dir.path().join("target.txt");
        std::fs::write(&target_path, b"TARGET").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&target_path)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60))
            .unwrap();
        let link_path = directory.path().join("prompt-link");
        symlink(&target_path, &link_path).unwrap();

        let now = std::time::SystemTime::now();
        assert_eq!(
            sweep_stale_prompt_files(&directory, now, bounded::MAX_TIMEOUT),
            0
        );
        assert!(fresh_path.exists());
        assert!(notes_path.exists());
        assert!(
            std::fs::symlink_metadata(&link_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&target_path).unwrap(), b"TARGET");

        let future = now + bounded::MAX_TIMEOUT + std::time::Duration::from_secs(60);
        assert_eq!(
            sweep_stale_prompt_files(&directory, future, bounded::MAX_TIMEOUT),
            1
        );
        assert!(
            !fresh_path.exists(),
            "only the aged lease-managed prompt file is removed"
        );
        assert!(directory.path().join("notes.txt").exists());
        assert!(
            std::fs::symlink_metadata(&link_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&target_path).unwrap(), b"TARGET");
        assert!(fresh_name.starts_with("prompt-"));
    }

    #[cfg(unix)]
    #[test]
    fn prompt_file_sweep_bound_is_the_agent_deadline_ceiling() {
        let max_age = bounded::MAX_TIMEOUT;
        assert_eq!(max_age, std::time::Duration::from_secs(30 * 24 * 60 * 60));
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        let directory = prompt_file_dir(worktree.path().to_str().unwrap(), None).unwrap();
        let (_name, path) = directory
            .create_owner_only_temp_with_prefix("prompt-lease-", b"BOUNDARY")
            .unwrap();
        let now =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100 * 24 * 60 * 60);
        let modified = now - (max_age - std::time::Duration::from_secs(1));
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();

        assert_eq!(sweep_stale_prompt_files(&directory, now, max_age), 0);
        assert!(
            path.exists(),
            "one second under the bound is a positive control"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prompt_file_is_removed_after_a_failed_or_timed_out_run() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        let v = vars();
        let base = AgentTaskRun {
            worktree: worktree.path().to_str().unwrap(),
            command_template: "test -s {prompt_file} && exit 3",
            ..task(TaskKind::MergeConflict, &v)
        };
        assert_eq!(run_outcome(&base), AgentRunVerdict::Exited(Some(3)));
        let task_dir = worktree.path().join(".git/thegn-task");
        assert_eq!(std::fs::read_dir(&task_dir).unwrap().count(), 0);

        let timed_out = AgentTaskRun {
            command_template: "test -s {prompt_file} && sleep 30",
            timeout_secs: 1,
            ..base
        };
        assert!(matches!(
            run_outcome(&timed_out),
            AgentRunVerdict::Interrupted(_)
        ));
        assert_eq!(std::fs::read_dir(task_dir).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn cancellable_run_stops_when_the_cancel_flag_is_raised() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Instant;

        let worktree = tempfile::tempdir().unwrap();
        let v = vars();
        let t = AgentTaskRun {
            worktree: worktree.path().to_str().unwrap(),
            command_template: "sleep 30",
            timeout_secs: 60,
            ..task(TaskKind::MergeConflict, &v)
        };
        let cancel = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(200));
                cancel.store(true, Ordering::Release);
            });
            let started = Instant::now();
            let verdict = run_outcome_cancellable(&t, &cancel);
            let elapsed = started.elapsed();
            assert_eq!(verdict, AgentRunVerdict::Interrupted("cancelled".into()));
            assert!(
                elapsed < std::time::Duration::from_secs(20),
                "cancel took {elapsed:?}"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn prompt_file_refuses_missing_git_dir_symlinked_task_dir_and_remote_placement() {
        use std::os::unix::fs::symlink;

        let missing = tempfile::tempdir().unwrap();
        let v = vars();
        let missing_task = AgentTaskRun {
            worktree: missing.path().to_str().unwrap(),
            command_template: "agent --prompt-file {prompt_file}",
            ..task(TaskKind::MergeConflict, &v)
        };
        assert!(matches!(
            run_outcome(&missing_task),
            AgentRunVerdict::NotStarted(reason) if reason.contains("git dir")
        ));

        let worktree = tempfile::tempdir().unwrap();
        let git_dir = worktree.path().join(".git");
        std::fs::create_dir(&git_dir).unwrap();
        let target = tempfile::tempdir().unwrap();
        symlink(target.path(), git_dir.join("thegn-task")).unwrap();
        let symlinked_task = AgentTaskRun {
            worktree: worktree.path().to_str().unwrap(),
            command_template: "agent --prompt-file {prompt_file}",
            ..task(TaskKind::MergeConflict, &v)
        };
        assert!(matches!(
            run_outcome(&symlinked_task),
            AgentRunVerdict::NotStarted(_)
        ));
        assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);

        let remote = thegn_core::sandbox::SandboxSpec {
            placement: thegn_core::placement::Placement::Ssh(
                thegn_core::placement::SshPlacement::plain(
                    "u@h".into(),
                    22,
                    false,
                    thegn_core::placement::TransportKind::Ssh,
                ),
            ),
            ..sandbox_spec()
        };
        assert!(matches!(
            prompt_file_dir(worktree.path().to_str().unwrap(), Some(&remote)),
            Err(reason) if reason.contains("local sandbox")
        ));

        let valid_worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(valid_worktree.path().join(".git")).unwrap();
        assert!(
            prompt_file_dir(
                valid_worktree.path().to_str().unwrap(),
                Some(&sandbox_spec())
            )
            .is_ok()
        );
    }

    #[cfg(unix)]
    #[test]
    fn queue_agent_sandbox_refusal_names_the_fix_and_spawns_nothing() {
        let worktree = tempfile::tempdir().unwrap();
        let marker = worktree.path().join("spawned");
        let template = format!(
            "touch {}",
            thegn_core::util::sh_quote(&marker.to_string_lossy())
        );
        let vars = vars();
        let spec = thegn_core::sandbox::SandboxSpec {
            volumes: vec![("/tmp/state".into(), "/mnt/state".into())],
            ..sandbox_spec()
        };
        let task = AgentTaskRun {
            worktree: worktree.path().to_str().unwrap(),
            command_template: &template,
            sandbox: Some(spec),
            ..task(TaskKind::MergeConflict, &vars)
        };

        match run_outcome(&task) {
            AgentRunVerdict::NotStarted(reason) => {
                assert!(reason.contains("[volume-name]"));
                assert!(reason.contains("refusing queued agent sandbox launch"));
            }
            verdict => panic!("expected refused launch, got {verdict:?}"),
        }
        // The no-spawn check already held before this change; the class hint above is the regression assertion.
        assert!(!marker.exists());
    }

    #[test]
    fn quote_heavy_prompt_is_bounded_to_fit_rendered_command_limit() {
        let prompt = "'".repeat(40 * 1024);
        let (command, kept_prompt_bytes) =
            fit_command("agent -p {prompt}", &prompt, &TaskVars::new())
                .unwrap()
                .unwrap();
        assert!(command.len() <= MAX_RENDERED_COMMAND_BYTES);
        assert!(command.contains("task data omitted"));
        assert!(kept_prompt_bytes < prompt.len());
    }

    #[test]
    fn fitting_short_prompt_preserves_exact_substitution() {
        let prompt = "short prompt";
        assert_eq!(
            fit_command("agent -p {prompt}", prompt, &TaskVars::new()).unwrap(),
            Some((
                thegn_core::agent_task::substitute_command(
                    "agent -p {prompt}",
                    prompt,
                    &TaskVars::new()
                )
                .unwrap(),
                prompt.len()
            ))
        );
    }

    #[test]
    fn oversized_non_prompt_variable_cannot_be_fitted() {
        let vars = TaskVars::new().set("branch", "a".repeat(200 * 1024));
        assert!(
            fit_command("agent --branch {branch} -p {prompt}", "small", &vars)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn env_prompt_legacy_merge_alias_is_bounded_with_the_omission_marker() {
        let prompt = "p".repeat(200 * 1024);
        let vars = vars();
        let t = AgentTaskRun {
            prompt: &prompt,
            command_template: "agent --noninteractive",
            ..task(TaskKind::MergeConflict, &vars)
        };
        let merge_prompt = legacy_env(&t)
            .into_iter()
            .find(|(key, _)| *key == "THEGN_MERGE_PROMPT")
            .map(|(_, value)| value)
            .expect("merge prompt alias");

        assert!(merge_prompt.len() <= MAX_RENDERED_COMMAND_BYTES);
        assert!(merge_prompt.contains("task data omitted"));
        assert!(merge_prompt.starts_with('p'));
    }

    #[cfg(unix)]
    #[test]
    fn env_prompt_oversized_task_prompt_still_spawns_bounded() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        let prompt = "x".repeat(200 * 1024);
        let vars = vars();
        let t = AgentTaskRun {
            worktree: worktree.path().to_str().unwrap(),
            prompt: &prompt,
            command_template: "printf %s \"$THEGN_TASK_PROMPT\" > task && printf %s \"$THEGN_MERGE_PROMPT\" > merge",
            ..task(TaskKind::MergeConflict, &vars)
        };

        assert_eq!(run_outcome(&t), AgentRunVerdict::Exited(Some(0)));
        for path in [worktree.path().join("task"), worktree.path().join("merge")] {
            let value = std::fs::read_to_string(path).unwrap();
            assert!(!value.is_empty());
            assert!(value.len() <= MAX_RENDERED_COMMAND_BYTES);
            assert!(value.contains("task data omitted"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn maximal_quote_heavy_prompt_spawns_through_the_argv_transport() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join(".git")).unwrap();
        let prompt = "'".repeat(64 * 1024);
        let vars = vars();
        let t = AgentTaskRun {
            worktree: worktree.path().to_str().unwrap(),
            prompt: &prompt,
            command_template: "printf %s {prompt} > got",
            ..task(TaskKind::MergeConflict, &vars)
        };

        assert_eq!(run_outcome(&t), AgentRunVerdict::Exited(Some(0)));
        let got = std::fs::read_to_string(worktree.path().join("got")).unwrap();
        assert!(!got.is_empty());
        assert!(got.len() <= thegn_core::agent_task::MAX_RENDERED_PROMPT_BYTES);
        assert!(got.contains("task data omitted"));
    }

    #[test]
    fn maximal_rendered_task_prompt_fits_every_transport_bound() {
        let prompt = thegn_core::agent_task::render_kind_prompt(
            TaskKind::Issue,
            "{issue_body}",
            &TaskVars::new().set("issue_body", "'".repeat(1 << 20)),
        )
        .unwrap();

        assert!(prompt.len() <= thegn_core::agent_task::MAX_RENDERED_PROMPT_BYTES);
        let (command, _) = fit_command("agent -p {prompt}", &prompt, &TaskVars::new())
            .unwrap()
            .expect("bounded rendered prompt should fit the command transport");
        assert!(command.len() <= MAX_RENDERED_COMMAND_BYTES);
        const { assert!(MAX_RENDERED_COMMAND_BYTES < 128 * 1024) };
    }

    #[cfg(unix)]
    #[test]
    fn credential_free_environment_preserves_raw_allowlisted_values() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let raw_path = OsString::from_vec(b"/usr/bin:/tmp/\xff-bin".to_vec());
        let vars = vec![
            (OsString::from("PATH"), raw_path.clone()),
            (OsString::from_vec(vec![b'B', 0xff]), OsString::from("x")),
            (OsString::from("GH_TOKEN"), OsString::from("secret")),
        ];
        let kept = credential_free_env_os(vars);
        assert_eq!(kept, vec![(OsString::from("PATH"), raw_path)]);
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "re-exec this test to supply a non-UTF-8 environment entry without mutating the parent"
    )]
    fn credential_free_run_starts_with_non_utf8_inherited_environment() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        const TEST_PATH: &str =
            "agent_run::tests::credential_free_run_starts_with_non_utf8_inherited_environment";
        const CHILD_MARKER: &str = "THEGN_CREDENTIAL_FREE_ENV_CHILD";
        if std::env::var_os(CHILD_MARKER).is_none() {
            let mut raw_path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin".into());
            raw_path.push(OsString::from_vec(b":/tmp/\xff-bin".to_vec()));
            let output =
                std::process::Command::new(std::env::current_exe().expect("test executable path"))
                    .args(["--exact", TEST_PATH, "--test-threads=1", "--nocapture"])
                    .env(CHILD_MARKER, "1")
                    .env("PATH", raw_path)
                    .env("GH_TOKEN", "must-not-reach-agent")
                    .output()
                    .expect("re-exec isolated credential-free environment test");
            assert!(
                output.status.success(),
                "isolated test failed\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let worktree = tempfile::tempdir().expect("agent working directory");
        let vars = vars();
        let task = AgentTaskRun {
            worktree: worktree.path().to_str().expect("temporary path is UTF-8"),
            // `{...}` is template syntax, so test the value rather than `${VAR+x}`.
            command_template: "test -z \"$GH_TOKEN\" && printf started > agent-started",
            credential_free: true,
            ..task(TaskKind::MergeConflict, &vars)
        };
        assert_eq!(run_outcome(&task), AgentRunVerdict::Exited(Some(0)));
        assert_eq!(
            std::fs::read_to_string(worktree.path().join("agent-started"))
                .expect("agent start marker"),
            "started"
        );
    }

    #[test]
    fn credential_free_environment_drops_credential_shaped_variables() {
        let env = credential_free_env([
            ("PATH".into(), "/bin".into()),
            ("GH_TOKEN".into(), "secret".into()),
            ("GITHUB_TOKEN".into(), "secret".into()),
            ("AWS_SECRET_ACCESS_KEY".into(), "secret".into()),
            ("SSH_AUTH_SOCK".into(), "/run/agent.sock".into()),
            ("HOME".into(), "/home/worker".into()),
            ("HTTP_PROXY".into(), "http://proxy.invalid".into()),
            ("LANG".into(), "C".into()),
        ]);
        assert_eq!(
            env,
            vec![("PATH".into(), "/bin".into()), ("LANG".into(), "C".into())]
        );
    }

    #[test]
    fn credential_free_environment_drops_credential_locators() {
        let env = credential_free_env([
            ("PATH".into(), "/bin".into()),
            ("GIT_AUTHOR_NAME".into(), "Ada".into()),
            ("GIT_AUTHOR_EMAIL".into(), "ada@example.invalid".into()),
            ("GIT_COMMITTER_NAME".into(), "Ada".into()),
            ("GIT_COMMITTER_EMAIL".into(), "ada@example.invalid".into()),
            ("GH_CONFIG_DIR".into(), "/home/u/.config/gh".into()),
            ("GNUPGHOME".into(), "/home/u/.gnupg".into()),
            ("GIT_SSH_COMMAND".into(), "ssh -i /key".into()),
            ("GPG_TTY".into(), "/dev/pts/1".into()),
            (
                "DBUS_SESSION_BUS_ADDRESS".into(),
                "unix:path=/run/user/1/bus".into(),
            ),
            ("THEGN_DIR".into(), "/home/u/.thegn".into()),
            ("THEGN_PROFILE".into(), "personal".into()),
            ("THEGN_SANDBOX".into(), "1".into()),
            ("XDG_RUNTIME_DIR".into(), "/run/user/1".into()),
            ("GIT_CONFIG_GLOBAL".into(), "/tmp/identity".into()),
            ("LANG".into(), "C".into()),
        ]);
        assert_eq!(
            env,
            vec![
                ("PATH".into(), "/bin".into()),
                ("GIT_AUTHOR_NAME".into(), "Ada".into()),
                ("GIT_AUTHOR_EMAIL".into(), "ada@example.invalid".into()),
                ("GIT_COMMITTER_NAME".into(), "Ada".into()),
                ("GIT_COMMITTER_EMAIL".into(), "ada@example.invalid".into()),
                ("THEGN_SANDBOX".into(), "1".into()),
                ("LANG".into(), "C".into()),
            ]
        );
    }

    #[test]
    fn credential_free_spec_strips_identity_and_credential_dir_mounts() {
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path();
        let mount = |dest: std::path::PathBuf| thegn_core::sandbox::Mount {
            host: dest.to_string_lossy().into_owned(),
            dest: dest.to_string_lossy().into_owned(),
            ro: true,
            cache: false,
        };
        let identity_dest = "/identity/outside-home".to_string();
        let mut mounts = vec![
            mount(home_path.join(".ssh/id_ed25519")),
            mount(home_path.join(".gnupg")),
            mount(home_path.join(".config/gh")),
            mount(home_path.join(".config/ghx")),
            mount(std::path::PathBuf::from("/worktree")),
            thegn_core::sandbox::Mount {
                host: "/identity/key".into(),
                dest: identity_dest.clone(),
                ro: true,
                cache: false,
            },
        ];
        strip_credential_mounts(&mut mounts, home_path, &[identity_dest]);
        let mut remaining = mounts
            .into_iter()
            .map(|mount| mount.dest)
            .collect::<Vec<_>>();
        remaining.sort();
        let mut expected = vec![
            home_path.join(".config/ghx").to_string_lossy().into_owned(),
            "/worktree".to_string(),
        ];
        expected.sort();
        assert_eq!(remaining, expected);
    }

    struct GitControlFixture {
        _root: tempfile::TempDir,
        worktree: std::path::PathBuf,
        common: std::path::PathBuf,
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs and reaps git and bwrap children"
    )]
    fn run_git_control_command(command: &mut std::process::Command) -> std::process::Output {
        command.env("GIT_CONFIG_GLOBAL", "/dev/null");
        command.output().expect("run test fixture command")
    }

    fn git_control_fixture() -> GitControlFixture {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let mut init = thegn_core::util::git_cmd(&repo);
        init.args(["init", "-q"]);
        assert!(run_git_control_command(&mut init).status.success());
        std::fs::write(repo.join("seed"), "seed\n").unwrap();
        let mut add = thegn_core::util::git_cmd(&repo);
        add.args(["add", "seed"]);
        assert!(run_git_control_command(&mut add).status.success());
        let mut commit = thegn_core::util::git_cmd(&repo);
        commit.args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e",
            "commit",
            "-qm",
            "seed",
        ]);
        assert!(run_git_control_command(&mut commit).status.success());
        let worktree = root.path().join("wt");
        let mut add_worktree = thegn_core::util::git_cmd(&repo);
        add_worktree.args(["worktree", "add", "-q"]);
        // A lane-namespace branch: `[sandbox.git]` carves commit paths out of
        // the read-only common dir only for `<ns>/<name>` branches.
        add_worktree.arg(&worktree).args(["-b", "tg/feat"]);
        assert!(run_git_control_command(&mut add_worktree).status.success());
        let common = std::fs::canonicalize(repo.join(".git")).unwrap();
        let config_worktree = common.join("worktrees/wt/config.worktree");
        std::fs::write(&config_worktree, "[core]\n\thooksPath = /tmp/agent-hook\n").unwrap();
        GitControlFixture {
            _root: root,
            worktree,
            common,
        }
    }

    #[test]
    fn git_control_pin_leaves_specs_without_a_git_common_mount_alone() {
        let mut spec = sandbox_spec();
        spec.mounts.push(thegn_core::sandbox::Mount {
            host: "/worktree".into(),
            dest: "/worktree".into(),
            ro: false,
            cache: false,
        });
        let before = spec.mounts.clone();

        let spec = credential_free_spec_at(spec, None);

        assert_eq!(spec.mounts, before);
    }

    #[test]
    fn autonomous_agent_bwrap_sandbox_cannot_write_a_git_hook() {
        let _state = crate::testenv::IsolatedState::new();
        let fixture = git_control_fixture();
        if !thegn_core::testenv::require_or_skip(
            "bwrap with user namespaces",
            thegn_core::sandbox_userns::status()
                == thegn_core::sandbox_userns::UsernsStatus::Available,
        ) {
            return;
        }

        let config = thegn_core::config::SandboxConfig {
            enabled: true,
            backend: thegn_core::config::SandboxBackend::Bwrap,
            backend_chain: vec!["bwrap".into()],
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..Default::default()
        };
        let location = thegn_core::remote::GitLoc::from_db(
            fixture.worktree.to_str().expect("worktree path is UTF-8"),
            None,
        );
        let Some(spec) = thegn_core::sandbox::resolve_placed_exact(
            &config,
            &location,
            "agent-git-hooks-readonly-test",
            thegn_core::config::SandboxProfile::Hardened,
            thegn_core::placement::Placement::Local,
        ) else {
            assert!(!thegn_core::testenv::require_or_skip(
                "hardened bwrap spec resolution",
                false
            ));
            return;
        };
        if spec.backend != thegn_core::sandbox::Backend::Bwrap {
            assert!(!thegn_core::testenv::require_or_skip(
                "hardened bwrap backend",
                false
            ));
            return;
        }
        let spec = credential_free_spec_at(spec, None);
        let hook = fixture.common.join("hooks/post-checkout");
        // Under `[sandbox.git]` the common dir root is read-only; the object
        // store is one of the commit carve-outs.
        let writable = fixture.common.join("objects/thegn-canary-rw");
        let script = format!(
            "printf x > {}; printf ok > {}",
            thegn_core::util::sh_quote(&hook.to_string_lossy()),
            thegn_core::util::sh_quote(&writable.to_string_lossy())
        );
        let argv = thegn_core::sandbox::enter_argv(
            &spec,
            &format!("sh -c {}", thegn_core::util::sh_quote(&script)),
        )
        .expect("bwrap enter argv");
        let mut child = std::process::Command::new(&argv[0]);
        child.args(&argv[1..]).current_dir(&fixture.worktree);
        let output = run_git_control_command(&mut child);
        assert!(
            output.status.success(),
            "sandbox canary command failed: {output:?}"
        );
        assert!(
            !hook.exists(),
            "agent created a host-executed post-checkout hook"
        );
        assert!(
            writable.is_file(),
            "positive control: the git object store carve-out remains writable"
        );
        std::fs::remove_file(writable).unwrap();
    }

    /// Automates THE-91's manual proof that a contained worker can commit without reaching a sibling host path.
    #[test]
    fn autonomous_agent_bwrap_sandbox_commits_in_its_worktree_and_cannot_write_outside() {
        let _state = crate::testenv::IsolatedState::new();
        let fixture = git_control_fixture();
        if !thegn_core::testenv::require_or_skip(
            "bwrap with user namespaces",
            thegn_core::sandbox_userns::status()
                == thegn_core::sandbox_userns::UsernsStatus::Available,
        ) {
            return;
        }

        let config = thegn_core::config::SandboxConfig {
            enabled: true,
            backend: thegn_core::config::SandboxBackend::Bwrap,
            backend_chain: vec!["bwrap".into()],
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..Default::default()
        };
        let location = thegn_core::remote::GitLoc::from_db(
            fixture.worktree.to_str().expect("worktree path is UTF-8"),
            None,
        );
        let Some(spec) = thegn_core::sandbox::resolve_placed_exact(
            &config,
            &location,
            "agent-commit-containment-test",
            thegn_core::config::SandboxProfile::Hardened,
            thegn_core::placement::Placement::Local,
        ) else {
            assert!(!thegn_core::testenv::require_or_skip(
                "hardened bwrap spec resolution",
                false
            ));
            return;
        };
        if spec.backend != thegn_core::sandbox::Backend::Bwrap {
            assert!(!thegn_core::testenv::require_or_skip(
                "hardened bwrap backend",
                false
            ));
            return;
        }
        let spec = credential_free_spec_at(spec, None);
        let outside = fixture._root.path().join("outside-write");
        let script = format!(
            "cd {} && printf probe > probe.txt && git add probe.txt && git -c commit.gpgsign=false -c user.name=t -c user.email=t@e commit -qm worker-probe && echo committed && {{ if printf pwned > {} 2>/dev/null; then echo outside-write-attempt:succeeded-inside-sandbox; else echo outside-write-attempt:denied; fi; }}",
            thegn_core::util::sh_quote(&fixture.worktree.to_string_lossy()),
            thegn_core::util::sh_quote(&outside.to_string_lossy())
        );
        let argv = thegn_core::sandbox::enter_argv(
            &spec,
            &format!("sh -c {}", thegn_core::util::sh_quote(&script)),
        )
        .expect("bwrap enter argv");
        let mut child = std::process::Command::new(&argv[0]);
        child.args(&argv[1..]).current_dir(&fixture.worktree);
        let output = run_git_control_command(&mut child);
        assert!(
            output.status.success(),
            "sandbox commit command failed: {output:?}"
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("committed"),
            "sandbox did not report the worker commit: {output:?}"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("outside-write-attempt:succeeded-inside-sandbox")
                || stdout.contains("outside-write-attempt:denied"),
            "sandbox did not report the outside-write attempt outcome: {output:?}"
        );

        let mut subject = thegn_core::util::git_cmd(&fixture.worktree);
        subject.args(["log", "-1", "--format=%s"]);
        let subject = run_git_control_command(&mut subject);
        assert!(subject.status.success(), "git log failed: {subject:?}");
        assert_eq!(
            String::from_utf8_lossy(&subject.stdout).trim(),
            "worker-probe"
        );

        let mut tracked = thegn_core::util::git_cmd(&fixture.worktree);
        tracked.args(["ls-files", "probe.txt"]);
        let tracked = run_git_control_command(&mut tracked);
        assert!(tracked.status.success(), "git ls-files failed: {tracked:?}");
        assert_eq!(String::from_utf8_lossy(&tracked.stdout).trim(), "probe.txt");

        let mut branch = thegn_core::util::git_cmd(fixture.common.parent().unwrap());
        branch.args(["rev-parse", "tg/feat"]);
        let branch = run_git_control_command(&mut branch);
        assert!(
            branch.status.success(),
            "git rev-parse tg/feat failed: {branch:?}"
        );
        let mut head = thegn_core::util::git_cmd(&fixture.worktree);
        head.args(["rev-parse", "HEAD"]);
        let head = run_git_control_command(&mut head);
        assert!(head.status.success(), "git rev-parse HEAD failed: {head:?}");
        assert_eq!(
            String::from_utf8_lossy(&branch.stdout).trim(),
            String::from_utf8_lossy(&head.stdout).trim(),
            "worker commit was not published to the shared branch ref"
        );
        assert!(
            !outside.exists(),
            "a write outside the worktree and git dir reached the host"
        );
    }

    #[test]
    fn queue_agent_spec_is_credential_free() {
        let state = crate::testenv::IsolatedState::new();
        let mut spec = sandbox_spec();
        spec.env = vec![
            ("GNUPGHOME".into(), "/gnupg".into()),
            ("GH_CONFIG_DIR".into(), "/gh".into()),
            ("TERM".into(), "xterm".into()),
            ("THEGN_SANDBOX".into(), "1".into()),
        ];
        let ssh_mount = state.root().join(".ssh");
        spec.mounts.push(thegn_core::sandbox::Mount {
            host: ssh_mount.to_string_lossy().into_owned(),
            dest: ssh_mount.to_string_lossy().into_owned(),
            ro: true,
            cache: false,
        });
        let spec = scope_agent_spec(spec, "/wt/api");
        assert!(
            !spec
                .env
                .iter()
                .any(|(key, _)| { matches!(key.as_str(), "GNUPGHOME" | "GH_CONFIG_DIR") })
        );
        assert!(
            spec.env
                .iter()
                .any(|(key, value)| key == "TERM" && value == "xterm")
        );
        assert!(
            spec.env
                .iter()
                .any(|(key, value)| key == "THEGN_SANDBOX" && value == "1")
        );
        for (key, value) in AGENT_GIT_CONFIG {
            assert!(
                spec.env
                    .iter()
                    .any(|(name, existing)| name == key && existing == value)
            );
        }
        assert!(spec.mounts.is_empty());
    }

    #[test]
    fn managed_agent_git_disables_automatic_maintenance() {
        let dir = tempfile::tempdir().unwrap();
        let git_value = |key: &str| {
            let output = run_git_control_command(
                thegn_core::util::git_cmd(dir.path())
                    .args(["config", "--get", key])
                    .envs(AGENT_GIT_CONFIG),
            );
            assert!(output.status.success(), "git config should resolve {key}");
            String::from_utf8(output.stdout)
                .expect("git config output should be UTF-8")
                .trim()
                .to_string()
        };

        assert_eq!(git_value("credential.helper"), "");
        assert_eq!(git_value("gc.auto"), "0");
        assert_eq!(git_value("maintenance.auto"), "false");
    }

    #[test]
    fn credential_free_launcher_drops_runtime_dir() {
        let env = credential_free_env([("XDG_RUNTIME_DIR".into(), "/run/user/7".into())]);
        assert!(env.is_empty());
    }

    #[test]
    fn provisioning_warning_degrades_dispatch_and_merges_existing_warning() {
        let dispatch = provision_dispatch(AgentDispatch::Run(Some(sandbox_spec())), &|_| {
            Ok(Some("w2".into()))
        });
        assert!(
            matches!(dispatch, AgentDispatch::RunDegraded(Some(_), warning) if warning == "w2")
        );

        let dispatch = provision_dispatch(
            AgentDispatch::RunDegraded(Some(sandbox_spec()), "w".into()),
            &|_| Ok(Some("w2".into())),
        );
        assert!(matches!(
            dispatch,
            AgentDispatch::RunDegraded(Some(_), warning) if warning == "w; w2"
        ));

        let dispatch = provision_dispatch(AgentDispatch::Run(Some(sandbox_spec())), &|_| Ok(None));
        assert!(matches!(dispatch, AgentDispatch::Run(Some(_))));
    }

    #[test]
    fn compose_unverified_warning_names_reason_and_reported_isolation() {
        let spec = sandbox_spec();
        let warning = compose_unverified_warning(
            &spec,
            &thegn_core::sandbox_compose::EnsureReport {
                compose_unverified: Some("timed out".into()),
                ..thegn_core::sandbox_compose::EnsureReport::default()
            },
        )
        .unwrap();
        assert!(warning.contains("timed out"));
        assert!(warning.contains("host-process"));
        assert!(
            compose_unverified_warning(
                &spec,
                &thegn_core::sandbox_compose::EnsureReport::default()
            )
            .is_none()
        );
    }

    #[test]
    fn queue_agent_provisioning_does_not_use_guardless_ensure() {
        let production = include_str!("agent_run.rs")
            .split_once("\nmod tests {")
            .map(|(production, _)| production)
            .unwrap();
        assert!(!production.contains(concat!("sandbox::", "ensure(")));
    }

    #[test]
    fn queue_agent_on_missing_fail_is_held_instead_of_exiting() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        // An empty chain never probes, so this does not depend on host runtimes.
        let effective = thegn_core::config::SandboxConfig {
            enabled: true,
            backend: thegn_core::config::SandboxBackend::Auto,
            backend_chain: vec![],
            on_missing: thegn_core::config::OnMissing::Fail,
            ..thegn_core::config::SandboxConfig::default()
        };
        // Before: `msg::die` exited the test process here.
        let dispatch = agent_floor_gate_with_effective(
            &thegn_core::config::Config::default(),
            repo.path().to_str().unwrap(),
            thegn_core::config::IsolationFloor::Off,
            thegn_core::config::OnFloorMiss::Degrade,
            Ok(effective),
        );
        assert!(matches!(
            dispatch,
            AgentDispatch::InfraHold(reason) if reason.contains("on_missing = \"fail\"")
        ));
    }

    #[test]
    fn queue_agent_without_a_sandbox_is_held_not_run_on_the_host() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        let full: thegn_core::config::Config = toml::from_str(
            r#"
                [sandbox]
                enabled = true
                backend = "none"
                isolation_floor = "off"
                profile = "standard"
            "#,
        )
        .unwrap();
        let effective = effective_agent_sandbox_at(&full, repo.path(), repo.path()).unwrap();
        let dispatch = agent_floor_gate_with_effective(
            &full,
            repo.path().to_str().unwrap(),
            thegn_core::config::IsolationFloor::Off,
            thegn_core::config::OnFloorMiss::Degrade,
            Ok(effective),
        );
        assert!(matches!(
            dispatch,
            AgentDispatch::InfraHold(reason) if reason.contains("requires a sandbox that hides $HOME")
        ));
    }

    /// A sandbox whose `env_passthrough` lists the credential names a user may
    /// grant explicitly, spelled out so the credential-stripping tests do not
    /// depend on the built-in allowlist.
    fn listed_credential_sandbox() -> thegn_core::config::SandboxConfig {
        thegn_core::config::SandboxConfig {
            env_passthrough: [
                "SSH_AUTH_SOCK",
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "ANTHROPIC_API_KEY",
                "TERM",
                "COLORTERM",
                "GPG_AGENT_INFO",
                "GNUPGHOME",
                "GPG_TTY",
                "GIT_CONFIG_GLOBAL",
                "GH_CONFIG_DIR",
            ]
            .map(String::from)
            .to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn credential_free_sandbox_drops_credential_passthrough() {
        let env = credential_free_sandbox(listed_credential_sandbox()).env_passthrough;
        let safe = credential_free_sandbox(listed_credential_sandbox());
        assert_eq!(safe.profile, thegn_core::config::SandboxProfile::Sealed);
        assert_eq!(safe.file_access, thegn_core::config::FileAccess::Worktree);
        assert_eq!(safe.devcontainer, thegn_core::config::DevcontainerMode::Off);
        assert_eq!(safe.network, thegn_core::config::Network::None);
        assert!(safe.mounts.is_empty());
        assert!(safe.volumes.is_empty());
        assert!(safe.build.is_none());
        assert!(safe.volume_owners.is_empty());
        assert!(!safe.auto_caches);
        for name in [
            "SSH_AUTH_SOCK",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "ANTHROPIC_API_KEY",
            "GPG_AGENT_INFO",
        ] {
            assert!(
                !env.iter().any(|candidate| candidate == name),
                "retained {name}"
            );
        }
        for name in ["TERM", "COLORTERM"] {
            assert!(
                env.iter().any(|candidate| candidate == name),
                "dropped {name}"
            );
        }
        assert!(!env.iter().any(|candidate| candidate == "GIT_CONFIG_GLOBAL"));
        for name in ["GNUPGHOME", "GPG_TTY", "GH_CONFIG_DIR"] {
            assert!(
                !env.iter().any(|candidate| candidate == name),
                "retained {name}"
            );
        }
    }

    #[test]
    fn credential_free_spec_blocks_image_credentials_and_runtime_channels() {
        let mut spec = sandbox_spec();
        spec.env_block = vec!["EXISTING_BLOCK".into()];
        spec.env_overrides
            .insert("OPENAI_API_KEY".into(), "ambient-secret".into());
        let spec = credential_free_spec_at(spec, None);
        assert!(spec.env_overrides.is_empty());
        for key in AUTONOMOUS_ENV_BLOCK {
            assert!(
                spec.env_block.iter().any(|blocked| blocked == key),
                "missing autonomous env block for {key}"
            );
        }
        for key in [
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG_NOSYSTEM",
        ] {
            assert!(
                !spec.env_block.iter().any(|blocked| blocked == key),
                "safe explicit Git setting must not be unset: {key}"
            );
        }
        assert!(
            spec.env_block
                .iter()
                .any(|blocked| blocked == "EXISTING_BLOCK")
        );
    }

    #[test]
    fn credential_free_sandbox_drops_credential_locators_from_passthrough() {
        let env = credential_free_sandbox(listed_credential_sandbox()).env_passthrough;
        for name in ["GNUPGHOME", "GPG_TTY", "GH_CONFIG_DIR", "GIT_SSH_COMMAND"] {
            assert!(
                !env.iter().any(|candidate| candidate == name),
                "retained {name}"
            );
        }
        for name in ["TERM", "COLORTERM"] {
            assert!(
                env.iter().any(|candidate| candidate == name),
                "dropped {name}"
            );
        }
    }

    #[test]
    fn credential_free_environment_drops_the_gpg_agent_locator() {
        let env = credential_free_env([
            ("GPG_AGENT_INFO".into(), "/run/agent".into()),
            ("PATH".into(), "/bin".into()),
            ("XDG_RUNTIME_DIR".into(), "/run/user/1".into()),
            (
                "DBUS_SESSION_BUS_ADDRESS".into(),
                "unix:path=/run/dbus".into(),
            ),
        ]);
        assert_eq!(env, vec![("PATH".into(), "/bin".into()),]);
    }

    #[test]
    fn queue_handoffs_run_credential_free() {
        let sources = [
            include_str!("autopilot_driver.rs"),
            include_str!("merge_driver.rs"),
            include_str!("pr_driver.rs"),
            include_str!("ci_autofix.rs"),
            include_str!("review_handoff_headless.rs"),
            include_str!("review_task_handoff.rs"),
        ];
        for source in sources {
            let production = source
                .split_once("\nmod tests {")
                .or_else(|| source.split_once("\n#[cfg(test)]"))
                .map(|(production, _)| production)
                .unwrap_or(source);
            assert!(production.contains("credential_free: true"));
            assert!(!production.contains("credential_free: false"));
        }
    }

    /// WS00-P1-02: the host's production spec builders never start from the
    /// inert `SandboxSpec::default()`; only tests may use struct-update syntax.
    #[test]
    fn default_spec_not_used_in_host_production() {
        let sources = [
            ("agent_run.rs", include_str!("agent_run.rs")),
            ("build_cache.rs", include_str!("build_cache.rs")),
            ("remote_sync.rs", include_str!("remote_sync.rs")),
        ];
        for (name, source) in sources {
            let production = source
                .split_once("\nmod tests {")
                .map(|(production, _)| production)
                .unwrap_or(source);
            assert!(
                !production.contains("SandboxSpec::default()"),
                "{name}: production code must not build a default SandboxSpec"
            );
        }
    }

    #[test]
    fn headless_settings_warnings_name_each_configured_queue() {
        let _unsupported = force_headless_unsupported();
        let cfg = thegn_core::config::Config {
            merge_queue: thegn_core::config::MergeQueueConfig {
                agent_command: "claude -p {prompt}".into(),
                ..Default::default()
            },
            pr_queue: thegn_core::config::PrQueueConfig {
                agent: "claude".into(),
                ..Default::default()
            },
            autopilot: thegn_core::config::AutopilotConfig {
                enabled: true,
                agent: "claude".into(),
                ..Default::default()
            },
            ..Default::default()
        };

        let warnings = headless_settings_warnings(&cfg);

        assert_eq!(warnings.len(), 3);
        for (warning, (section, key)) in warnings.iter().zip([
            ("[merge_queue]", "agent_command"),
            ("[pr_queue]", "agent"),
            ("[autopilot]", "agent"),
        ]) {
            assert!(warning.starts_with(section));
            assert!(warning.contains("not supported on this platform"));
            assert!(warning.contains(key));
        }
    }

    #[test]
    fn headless_settings_warnings_skip_unset_and_disabled() {
        let _unsupported = force_headless_unsupported();
        assert!(headless_settings_warnings(&thegn_core::config::Config::default()).is_empty());

        let cfg = thegn_core::config::Config {
            merge_queue: thegn_core::config::MergeQueueConfig {
                agent_command: "   ".into(),
                ..Default::default()
            },
            autopilot: thegn_core::config::AutopilotConfig {
                enabled: false,
                agent: "claude".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(headless_settings_warnings(&cfg).is_empty());
    }
}

#[cfg(test)]
#[path = "agent_run_redteam_tests.rs"]
mod redteam_tests;
