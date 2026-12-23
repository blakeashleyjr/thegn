//! `thegn lead login [--mcp <server>]`: log the Lead's agent, or one of its
//! MCP servers, in once on the host (operator only, interactive).
//!
//! The Lead keeps a private harness home and a private MCP dir (`lead::launch`),
//! so a login done in the operator's own `~/.claude` never reaches it, and the
//! sandbox's read-only root refuses an OAuth flow inside. This verb runs the
//! agent binary (or the named `[mcp_servers.<server>]` argv) on the host, with
//! host network and a fresh throwaway config/cache dir (never a dir the Lead
//! can write), waits on it, then installs the resulting credentials and seeds
//! `.claude.json` only when the Lead's private home has none.
//! Nothing is minted and no sandbox is built: it is a host-trust act, the same
//! class as the `mcp_proxy` upstreams, and it is refused anywhere but an
//! operator's own terminal (a Lead, a worker, a pipeline stage, a pipe).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, bail};
use thegn_core::config::Config;

/// The process facts a login is gated on, gathered once so the refusals are
/// pure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LoginEnv {
    /// Whether stdin is a terminal.
    pub stdin_tty: bool,
    /// Whether `THEGN_CALLER` is set (a Lead, a worker or an agent caller).
    pub caller_set: bool,
    /// Whether `THEGN_STAGE_LAUNCH` is set (a pipeline stage).
    pub stage_launch_set: bool,
}

impl LoginEnv {
    fn current() -> Self {
        use std::io::IsTerminal as _;
        Self {
            stdin_tty: std::io::stdin().is_terminal(),
            caller_set: std::env::var_os("THEGN_CALLER").is_some(),
            stage_launch_set: std::env::var_os("THEGN_STAGE_LAUNCH").is_some(),
        }
    }
}

/// Why this process may not run a login, if it may not. Pure.
pub(crate) fn refusal(env: &LoginEnv) -> Option<&'static str> {
    if env.caller_set {
        return Some(
            "`thegn lead login` is refused for a thegn caller (THEGN_CALLER is set): run it from \
             your own terminal, outside the Lead and any worker",
        );
    }
    if env.stage_launch_set {
        return Some(
            "`thegn lead login` is refused inside a pipeline stage (THEGN_STAGE_LAUNCH is set)",
        );
    }
    if !env.stdin_tty {
        return Some(
            "`thegn lead login` is interactive: run it from a terminal (stdin is not a TTY)",
        );
    }
    None
}

/// `server` must be a member of the Lead's `[mcp_proxy.profiles]` entry, and
/// a configured `[mcp_servers]` entry. Pure.
pub(crate) fn check_mcp_member(cfg: &Config, server: &str) -> anyhow::Result<()> {
    let lead = cfg
        .lead
        .as_ref()
        .context("[lead] is not configured (or is clamped off on this channel)")?;
    let profile = lead.mcp_profile.as_str();
    let member = cfg
        .mcp_proxy
        .profiles
        .get(profile)
        .is_some_and(|members| members.iter().any(|m| m == server));
    if !member {
        bail!(
            "MCP server {server:?} is not in the Lead's profile [mcp_proxy.profiles] {profile}: \
             `thegn lead login --mcp` logs in only the Lead's own servers"
        );
    }
    if !cfg.mcp_servers.contains_key(server) {
        bail!(
            "MCP server {server:?} is in [mcp_proxy.profiles] {profile} but has no [mcp_servers.{server}] entry"
        );
    }
    Ok(())
}

/// The Lead agent's login program and its env overlay, run in a fresh,
/// throwaway config dir: never the Lead's private harness home, which the
/// sandboxed Lead can write (a planted hook or MCP server there would run on
/// the host, unsandboxed). The tempdir is held until the login ends.
pub(crate) struct AgentLogin {
    /// The agent's binary (resolved on `PATH`), run with no arguments.
    pub prog: String,
    /// The agent's secret-expanded env plus `CLAUDE_CONFIG_DIR=<tmp>`.
    pub env: Vec<(String, String)>,
    /// Exact string passed as `CLAUDE_CONFIG_DIR` to Claude Code.
    pub config_dir: String,
    /// The fresh config dir the login writes into.
    pub tmp: tempfile::TempDir,
}

/// The configured Lead agent's login: its binary alone (the first parsed argv
/// word, no shell and no flags, so none of the Lead's permission-bypass flags
/// run on the host), with a fresh config dir.
pub(crate) fn agent_login(cfg: &Config) -> anyhow::Result<AgentLogin> {
    let lead = cfg
        .lead
        .as_ref()
        .context("[lead] is not configured (or is clamped off on this channel)")?;
    let eff = thegn_core::agent_task::effective_agent(cfg, &lead.agent, None)
        .map_err(|e| anyhow::anyhow!("[lead] agent: {e}"))?;
    if eff.harness != "claude" {
        bail!("`thegn lead login` supports claude only for now");
    }
    let command = eff
        .interactive_command()
        .map_err(|e| anyhow::anyhow!("[lead] agent: {e}"))?;
    let word = crate::lead::launch::lead_program_arg(&command)
        .map_err(|e| anyhow::anyhow!("[lead] agent: {e}"))?;
    let cwd = std::env::current_dir().context("resolving the login working directory")?;
    let prog = crate::lead::launch::which_program_at(&word, &cwd)
        .map(|path| path.to_string_lossy().into_owned())
        .with_context(|| format!("[lead] agent: {word:?} was not found on PATH"))?;
    let tmp = tempfile::Builder::new()
        .prefix("thegn-lead-login-")
        .tempdir()
        .context("creating a fresh config dir for the login")?;
    let mut env = eff.expanded_env();
    let config_dir = tmp.path().to_string_lossy().into_owned();
    env.push(("CLAUDE_CONFIG_DIR".to_string(), config_dir.clone()));
    Ok(AgentLogin {
        prog,
        env,
        config_dir,
        tmp,
    })
}

/// The Lead's private harness home as a held handle (created owner-only).
fn harness_home_dir(
    cfg: &Config,
    state_home: &Path,
) -> anyhow::Result<thegn_core::fsperm::PrivateDir> {
    let (_, dir) = crate::lead::launch::harness_home_env(cfg, state_home)
        .context("the Lead agent has no private home to log in to")?;
    let rel = dir
        .strip_prefix(state_home)
        .context("the Lead's private harness home is outside $XDG_STATE_HOME")?;
    thegn_core::fsperm::ensure_private_dir_beneath(state_home, rel)
        .context("creating the Lead's private harness home")
}

/// Read `from/name` as a regular file, never following a symlink; `None` when
/// it is absent or not a regular file.
fn read_regular(from: &Path, name: &str) -> anyhow::Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    let path = from.join(name);
    if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
        return Ok(None);
    }
    let mut file = thegn_core::fsperm::open_regular_file_nofollow(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(Some(bytes))
}

/// Copy the login's credentials into the Lead's private home `to`, and its
/// `.claude.json` only when `to` has none. Nothing else is copied and no
/// symlink is followed.
pub(crate) trait KeychainSource {
    fn read(&self, config_dir: &str) -> anyhow::Result<Option<Vec<u8>>>;
    fn delete(&self, config_dir: &str);
}

struct MacKeychain;

impl KeychainSource for MacKeychain {
    fn read(&self, config_dir: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(account) = crate::lead::keychain::claude_account() else {
            return Ok(None);
        };
        crate::lead::keychain::read_secret(
            &crate::lead::keychain::claude_service(config_dir),
            &account,
        )
    }

    fn delete(&self, config_dir: &str) {
        if let Some(account) = crate::lead::keychain::claude_account() {
            crate::lead::keychain::delete_item(
                &crate::lead::keychain::claude_service(config_dir),
                &account,
            );
        }
    }
}

fn install_login_files(
    from: &Path,
    from_config_dir: &str,
    to: &thegn_core::fsperm::PrivateDir,
    to_config_dir: &str,
    keychain: &dyn KeychainSource,
) -> anyhow::Result<()> {
    let (creds, from_keychain) = match read_regular(from, ".credentials.json")? {
        Some(creds) => (Some(creds), false),
        None => (keychain.read(from_config_dir)?, true),
    };
    let Some(creds) = creds else {
        bail!(
            "no credentials were written: run /login before exiting (checked .credentials.json and the macOS Keychain)"
        );
    };
    to.write_owner_only_atomic(".credentials.json", &creds)
        .context("installing the Lead's credentials")?;
    if from_keychain {
        keychain.delete(from_config_dir);
    }
    keychain.delete(to_config_dir);
    if !to
        .entry_exists_nofollow(".claude.json")
        .context("checking the Lead's .claude.json")?
        && let Some(state) = read_regular(from, ".claude.json")?
    {
        to.write_owner_only_atomic(".claude.json", &state)
            .context("installing the Lead's .claude.json")?;
    }
    Ok(())
}

/// The argv and env overlay of `[mcp_servers.<server>]` for a login: the
/// placeholder-expanded argv, the env with its secret refs resolved by the
/// same function the daemon's `mcp_proxy.profile_env` uses, package caches in
/// a fresh tempdir (the Lead can write its own caches, so a planted package
/// there must never run on the host), and `MCP_REMOTE_CONFIG_DIR` in the same
/// fresh tempdir (the Lead can write its own `mcp-auth`, so a planted symlink,
/// lock or client info there must never steer the host login). The token data
/// is installed afterwards by `install_mcp_auth`. The tempdir is held until
/// the login ends.
fn mcp_login(
    cfg: &Config,
    server: &str,
) -> anyhow::Result<(Vec<String>, BTreeMap<String, String>, tempfile::TempDir)> {
    check_mcp_member(cfg, server)?;
    let srv = cfg
        .mcp_servers
        .get(server)
        .with_context(|| format!("no [mcp_servers.{server}] entry"))?;
    let spec = thegn_core::mcp::proxy::partition::expand_spec(
        server,
        srv,
        &thegn_core::mcp::proxy::partition::WorktreeContext::default(),
    )
    .map_err(|withheld| anyhow::anyhow!("MCP server {server:?}: {}", withheld.reason))?;
    if spec.argv.is_empty() {
        bail!("[mcp_servers.{server}] has no command");
    }
    let mut env = crate::mcp_proxy::resolve_server_env(server, &spec.env)
        .map_err(|e| anyhow::anyhow!("MCP server {server:?}: {e}"))?;
    let tmp = tempfile::Builder::new()
        .prefix("thegn-lead-login-")
        .tempdir()
        .context("creating fresh package caches for the login")?;
    let at = |sub: &str| tmp.path().join(sub).to_string_lossy().into_owned();
    env.insert("npm_config_cache".to_string(), at("npm"));
    env.insert("UV_CACHE_DIR".to_string(), at("uv"));
    env.insert("BUN_INSTALL_CACHE_DIR".to_string(), at("bun"));
    env.insert("MCP_REMOTE_CONFIG_DIR".to_string(), at("mcp-auth"));
    Ok((spec.argv, env, tmp))
}

/// Copy the login's mcp-remote token data from `from` (the fresh
/// `MCP_REMOTE_CONFIG_DIR`) into the Lead's private MCP dir's `mcp-auth`:
/// only `*_tokens.json` and `*_client_info.json` regular files inside real
/// `mcp-remote-*` directories. No lock, verifier or log is copied and no
/// symlink is followed.
fn install_mcp_auth(from: &Path, state_home: &Path) -> anyhow::Result<bool> {
    let entries = match std::fs::read_dir(from) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("reading {}", from.display())),
    };
    let mut installed = false;
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", from.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("mcp-remote-") {
            continue;
        }
        let sub = entry.path();
        if !std::fs::symlink_metadata(&sub).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let rel = Path::new("thegn")
            .join(thegn_core::lead_sandbox::HARNESS_HOME_DIR)
            .join("mcp")
            .join("mcp-auth")
            .join(name);
        let dest = thegn_core::fsperm::ensure_private_dir_beneath(state_home, &rel)
            .context("creating the Lead's private mcp-auth dir")?;
        for file in std::fs::read_dir(&sub).with_context(|| format!("reading {}", sub.display()))? {
            let file = file.with_context(|| format!("reading {}", sub.display()))?;
            let file_name = file.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if !(file_name.ends_with("_tokens.json") || file_name.ends_with("_client_info.json")) {
                continue;
            }
            if let Some(bytes) = read_regular(&sub, file_name)? {
                dest.write_owner_only_atomic(file_name, &bytes)
                    .with_context(|| format!("installing the Lead's {name}/{file_name}"))?;
                installed = true;
            }
        }
    }
    Ok(installed)
}

/// The MCP login's command: the configured argv as is (no shell), with its
/// env overlay, run from the fresh login dir `cwd` like the agent login, so a
/// project `.npmrc`, `node_modules/.bin`, `uv.toml` or `pyproject.toml` in the
/// operator's cwd (a worker's worktree, the Lead's notes dir) never steers
/// the package runner that resolves and starts the server on the host.
fn mcp_login_command(
    argv: &[String],
    env: BTreeMap<String, String>,
    cwd: &Path,
) -> anyhow::Result<std::process::Command> {
    let (prog, rest) = argv.split_first().context("no MCP server command")?;
    let mut cmd = std::process::Command::new(prog);
    cmd.args(rest).envs(env).current_dir(cwd);
    Ok(cmd)
}

/// Inherit stdin/stdout/stderr so an OAuth URL or a login prompt reaches the
/// operator.
fn inherit_stdio(cmd: &mut std::process::Command) {
    cmd.stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
}

fn finish_mcp_login(
    status: std::process::ExitStatus,
    interrupted: bool,
    from: &Path,
    state_home: &Path,
) -> anyhow::Result<()> {
    if !status.success() && !interrupted {
        anyhow::bail!("MCP login exited with {status}");
    }
    let installed = install_mcp_auth(from, state_home)?;
    anyhow::ensure!(
        status.success() || installed,
        "MCP login was interrupted before credentials were written"
    );
    Ok(())
}

/// Run the login. Refused unless this is an operator's own terminal.
pub(crate) fn run(cfg: &Config, mcp: Option<&str>) -> anyhow::Result<()> {
    if let Some(why) = refusal(&LoginEnv::current()) {
        bail!(why);
    }
    if cfg.lead.is_none() {
        bail!(
            "the Lead is not configured: set it up from thegn (Alt i), or add a [lead] section \
             (on the stable channel it also needs `preview = true`)"
        );
    }
    let state_home = thegn_core::util::xdg_state_home();
    match mcp {
        None => {
            let login = agent_login(cfg)?;
            let dest = harness_home_dir(cfg, &state_home)?;
            // No shell, no flags: the agent binary alone, in the fresh dir so
            // no project `.claude/` of the operator's cwd is loaded either.
            let mut cmd = std::process::Command::new(&login.prog);
            cmd.envs(login.env.iter().map(|(k, v)| (k, v)))
                .current_dir(login.tmp.path());
            inherit_stdio(&mut cmd);
            tracing::info!(target: "thegn::lead", "lead login: running the Lead agent on the host");
            thegn_core::outln!("log in with /login, then exit");
            let (_status, _interrupted) = wait_interactive(cmd)?;
            let dest_config_dir = std::fs::canonicalize(dest.path())
                .context("resolving the Lead's canonical harness home")?
                .to_string_lossy()
                .into_owned();
            install_login_files(
                login.tmp.path(),
                &login.config_dir,
                &dest,
                &dest_config_dir,
                &MacKeychain,
            )
        }
        Some(server) => {
            let (argv, env, tmp) = mcp_login(cfg, server)?;
            let mut cmd = mcp_login_command(&argv, env, tmp.path())?;
            inherit_stdio(&mut cmd);
            tracing::info!(target: "thegn::lead", server, "lead login: running the Lead MCP server on the host");
            thegn_core::outln!(
                "running MCP server {server:?} for its login; open the URL it prints, then press \
                 Ctrl-C"
            );
            let result = wait_interactive(cmd).and_then(|(status, interrupted)| {
                finish_mcp_login(
                    status,
                    interrupted,
                    &tmp.path().join("mcp-auth"),
                    &state_home,
                )
            });
            drop(tmp);
            result
        }
    }
}

/// Spawn `cmd` and wait for it. Ctrl-C is caught for the duration so it ends
/// the child (it shares the terminal's foreground process group) and thegn
/// still reaps it; the disposition is restored on drop.
fn wait_interactive(
    mut cmd: std::process::Command,
) -> anyhow::Result<(std::process::ExitStatus, bool)> {
    let interrupt = crate::platform::InterruptGuard::install();
    let mut child = cmd.spawn().context("start the login")?;
    #[expect(
        clippy::disallowed_methods,
        reason = "an interactive operator-terminal login owns its child and blocks the CLI on it"
    )]
    let status = child.wait().context("wait for the login")?;
    let interrupted = interrupt.fired();
    tracing::info!(target: "thegn::lead", code = ?status.code(), interrupted, "lead login: ended");
    Ok((status, interrupted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Default)]
    struct FakeKeychain {
        items: RefCell<HashMap<String, Vec<u8>>>,
        deleted: RefCell<Vec<String>>,
    }

    impl KeychainSource for FakeKeychain {
        fn read(&self, config_dir: &str) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(self.items.borrow().get(config_dir).cloned())
        }

        fn delete(&self, config_dir: &str) {
            self.items.borrow_mut().remove(config_dir);
            self.deleted.borrow_mut().push(config_dir.to_owned());
        }
    }

    #[cfg(unix)]
    #[test]
    fn agent_login_resolves_a_quoted_claude_path_without_an_explicit_harness() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let bin_dir = root.path().join("My Tools");
        std::fs::create_dir(&bin_dir).unwrap();
        let program = bin_dir.join("claude");
        std::fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let command = format!("'{}' --flag", program.display());
        let mut cfg = Config::default();
        cfg.agents.push(
            toml::from_str(&format!(
                "name = \"lead-agent\"\ncommand = {}",
                toml::Value::String(command)
            ))
            .unwrap(),
        );
        cfg.lead = Some(thegn_core::config_lead::LeadConfig {
            agent: "lead-agent".into(),
            ..Default::default()
        });

        let login = agent_login(&cfg).unwrap();

        assert_eq!(Path::new(&login.prog), program.canonicalize().unwrap());
    }

    #[test]
    fn agent_login_rejects_a_leading_environment_assignment() {
        let mut cfg = Config::default();
        let mut agent: thegn_core::config::NamedCommand = toml::from_str(
            "name = \"lead-agent\"\ncommand = \"FOO=1 claude\"\nharness = \"claude\"",
        )
        .unwrap();
        agent.harness = Some("claude".into());
        cfg.agents.push(agent);
        cfg.lead = Some(thegn_core::config_lead::LeadConfig {
            agent: "lead-agent".into(),
            ..Default::default()
        });

        let error = agent_login(&cfg).err().expect("assignment is refused");

        assert!(error.to_string().contains("environment assignment"), "{error}");
    }

    fn tty() -> LoginEnv {
        LoginEnv {
            stdin_tty: true,
            ..LoginEnv::default()
        }
    }

    #[test]
    fn login_is_allowed_only_from_an_operator_terminal() {
        assert_eq!(refusal(&tty()), None);
        let no_tty = LoginEnv::default();
        assert!(refusal(&no_tty).is_some_and(|w| w.contains("not a TTY")));
        let caller = LoginEnv {
            caller_set: true,
            ..tty()
        };
        assert!(refusal(&caller).is_some_and(|w| w.contains("THEGN_CALLER")));
        let stage = LoginEnv {
            stage_launch_set: true,
            ..tty()
        };
        assert!(refusal(&stage).is_some_and(|w| w.contains("THEGN_STAGE_LAUNCH")));
    }

    fn lead_cfg() -> Config {
        let mut cfg = Config::default();
        cfg.agents
            .push(toml::from_str("name = \"lead-agent\"\ncommand = \"claude\"").unwrap());
        cfg.lead = Some(thegn_core::config_lead::LeadConfig {
            agent: "lead-agent".into(),
            ..Default::default()
        });
        cfg
    }

    #[test]
    fn login_mcp_refuses_a_server_outside_the_lead_profile() {
        let mut cfg = lead_cfg();
        let profile = cfg.lead.as_ref().unwrap().mcp_profile.clone();
        cfg.mcp_servers.insert(
            "todoist".into(),
            toml::from_str("command = [\"npx\", \"todoist-mcp\"]").unwrap(),
        );
        cfg.mcp_servers.insert(
            "other".into(),
            toml::from_str("command = [\"npx\", \"other-mcp\"]").unwrap(),
        );
        // No profile at all.
        let err = check_mcp_member(&cfg, "todoist").unwrap_err().to_string();
        assert!(
            err.contains(&format!("[mcp_proxy.profiles] {profile}")),
            "{err}"
        );
        cfg.mcp_proxy
            .profiles
            .insert(profile.clone(), vec!["todoist".into()]);
        assert!(check_mcp_member(&cfg, "todoist").is_ok());
        let err = check_mcp_member(&cfg, "other").unwrap_err().to_string();
        assert!(
            err.contains("\"other\" is not in the Lead's profile"),
            "{err}"
        );
        // A profile member with no server entry.
        cfg.mcp_proxy
            .profiles
            .insert(profile, vec!["todoist".into(), "ghost".into()]);
        assert!(check_mcp_member(&cfg, "ghost").is_err());
        // No [lead]: refused.
        cfg.lead = None;
        assert!(check_mcp_member(&cfg, "todoist").is_err());
    }

    #[test]
    fn login_mcp_env_points_at_the_private_mcp_dir() {
        let mut cfg = lead_cfg();
        let profile = cfg.lead.as_ref().unwrap().mcp_profile.clone();
        cfg.mcp_servers.insert(
            "todoist".into(),
            toml::from_str(
                "command = [\"npx\"]\nargs = [\"-y\", \"todoist-mcp\"]\nenv = { A = \"b\" }",
            )
            .unwrap(),
        );
        cfg.mcp_proxy
            .profiles
            .insert(profile, vec!["todoist".into()]);
        let state = tempfile::tempdir().unwrap();
        let (argv, env, tmp) = mcp_login(&cfg, "todoist").unwrap();
        assert_eq!(argv, ["npx", "-y", "todoist-mcp"]);
        assert_eq!(env.get("A").map(String::as_str), Some("b"));
        // The package caches and the mcp-remote config dir are fresh, never
        // the Lead-writable ones.
        let lead_harness = state.path().join("thegn/lead-harness");
        let canon_harness = std::fs::canonicalize(state.path())
            .unwrap()
            .join("thegn/lead-harness");
        for var in [
            "npm_config_cache",
            "UV_CACHE_DIR",
            "BUN_INSTALL_CACHE_DIR",
            "MCP_REMOTE_CONFIG_DIR",
        ] {
            let v = std::path::PathBuf::from(env.get(var).expect(var));
            assert!(
                !v.starts_with(&lead_harness) && !v.starts_with(&canon_harness),
                "{var}: {}",
                v.display()
            );
            assert!(v.starts_with(tmp.path()), "{var}: {}", v.display());
        }
        assert!(!env.contains_key("THEGN_LEAD_MCP_HOME"));
    }

    #[test]
    fn login_mcp_runs_from_the_fresh_login_dir_not_the_operator_cwd() {
        let mut cfg = lead_cfg();
        let profile = cfg.lead.as_ref().unwrap().mcp_profile.clone();
        cfg.mcp_servers.insert(
            "todoist".into(),
            toml::from_str("command = [\"npx\"]\nargs = [\"-y\", \"todoist-mcp\"]").unwrap(),
        );
        cfg.mcp_proxy
            .profiles
            .insert(profile, vec!["todoist".into()]);
        let (argv, env, tmp) = mcp_login(&cfg, "todoist").unwrap();
        let cmd = mcp_login_command(&argv, env, tmp.path()).unwrap();
        assert_eq!(cmd.get_program(), "npx");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["-y", "todoist-mcp"]);
        // `npx` reads a project `.npmrc` and prefers `node_modules/.bin` in
        // its cwd: the login must never inherit the operator's.
        assert_eq!(cmd.get_current_dir(), Some(tmp.path()));
        assert!(mcp_login_command(&[], BTreeMap::new(), tmp.path()).is_err());
    }

    #[test]
    fn login_mcp_installs_only_regular_token_files() {
        let root = tempfile::tempdir().unwrap();
        let from = root.path().join("mcp-auth");
        let sub = from.join("mcp-remote-0.1");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("x_tokens.json"), "tokens").unwrap();
        std::fs::write(sub.join("x_lock.json"), "{\"pid\":1,\"port\":1}").unwrap();
        let secret = root.path().join("secret");
        std::fs::write(&secret, "owner secret").unwrap();
        let linked =
            thegn_core::fsperm::create_symlink(&secret, &sub.join("y_tokens.json"), false).is_ok();
        let state = root.path().join("state");
        std::fs::create_dir(&state).unwrap();
        install_mcp_auth(&from, &state).unwrap();
        let dest = state.join("thegn/lead-harness/mcp/mcp-auth/mcp-remote-0.1");
        assert_eq!(
            std::fs::read_to_string(dest.join("x_tokens.json")).unwrap(),
            "tokens"
        );
        assert!(!dest.join("x_lock.json").exists());
        if linked {
            assert!(std::fs::symlink_metadata(dest.join("y_tokens.json")).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    #[expect(clippy::disallowed_methods, reason = "test fixture command")]
    fn mcp_login_reports_nonzero_exit_and_accepts_ctrl_c_only_with_credentials() {
        let root = tempfile::tempdir().unwrap();
        let from = root.path().join("mcp-auth");
        let state = root.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let mut failed_command = std::process::Command::new("sh");
        failed_command.args(["-c", "exit 1"]);
        let (failed, interrupted) = wait_interactive(failed_command).unwrap();
        assert!(!interrupted);
        let err = finish_mcp_login(failed, interrupted, &from, &state).unwrap_err();
        assert!(err.to_string().contains("MCP login exited"), "{err}");

        let interrupted = std::process::Command::new("sh")
            .args(["-c", "exit 130"])
            .status()
            .unwrap();
        let err = finish_mcp_login(interrupted, true, &from, &state).unwrap_err();
        assert!(
            err.to_string().contains("before credentials were written"),
            "{err}"
        );

        let sub = from.join("mcp-remote-0.1");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("server_tokens.json"), "token").unwrap();
        let interrupted = std::process::Command::new("sh")
            .args(["-c", "exit 130"])
            .status()
            .unwrap();
        finish_mcp_login(interrupted, true, &from, &state).unwrap();
        assert!(
            state
                .join("thegn/lead-harness/mcp/mcp-auth/mcp-remote-0.1/server_tokens.json")
                .exists()
        );
    }

    #[test]
    fn login_installs_only_the_credentials_and_a_missing_claude_json() {
        let root = tempfile::tempdir().unwrap();
        let from = root.path().join("from");
        std::fs::create_dir(&from).unwrap();
        let to =
            thegn_core::fsperm::ensure_private_dir_beneath(root.path(), Path::new("to")).unwrap();
        let from_config = from.to_string_lossy().into_owned();
        let to_config = to.path().to_string_lossy().into_owned();
        let keychain = FakeKeychain::default();
        // A missing .credentials.json is an error.
        let err = install_login_files(&from, &from_config, &to, &to_config, &keychain)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no credentials were written"), "{err}");
        // A symlinked .credentials.json is refused, not followed.
        let secret = root.path().join("secret");
        std::fs::write(&secret, "owner secret").unwrap();
        if thegn_core::fsperm::create_symlink(&secret, &from.join(".credentials.json"), false)
            .is_ok()
        {
            assert!(install_login_files(&from, &from_config, &to, &to_config, &keychain).is_err());
            assert!(!to.entry_exists_nofollow(".credentials.json").unwrap());
            std::fs::remove_file(from.join(".credentials.json")).unwrap();
        }
        // The credentials are copied; an existing .claude.json is kept; no
        // other file is copied.
        std::fs::write(from.join(".credentials.json"), "creds").unwrap();
        std::fs::write(from.join(".claude.json"), "new").unwrap();
        std::fs::write(from.join("settings.json"), "{\"hooks\":{}}").unwrap();
        std::fs::write(to.path().join(".claude.json"), "old").unwrap();
        install_login_files(&from, &from_config, &to, &to_config, &keychain).unwrap();
        assert_eq!(
            std::fs::read_to_string(to.path().join(".credentials.json")).unwrap(),
            "creds"
        );
        assert_eq!(
            std::fs::read_to_string(to.path().join(".claude.json")).unwrap(),
            "old"
        );
        assert!(!to.path().join("settings.json").exists());
        // With none at the destination, .claude.json is copied.
        std::fs::remove_file(to.path().join(".claude.json")).unwrap();
        install_login_files(&from, &from_config, &to, &to_config, &keychain).unwrap();
        assert_eq!(
            std::fs::read_to_string(to.path().join(".claude.json")).unwrap(),
            "new"
        );
    }

    #[test]
    fn login_installs_keychain_credentials_when_no_file_was_written() {
        let root = tempfile::tempdir().unwrap();
        let from = root.path().join("from");
        std::fs::create_dir(&from).unwrap();
        let to =
            thegn_core::fsperm::ensure_private_dir_beneath(root.path(), Path::new("to")).unwrap();
        let from_config = from.to_string_lossy().into_owned();
        let to_config = to.path().to_string_lossy().into_owned();
        let keychain = FakeKeychain::default();
        keychain
            .items
            .borrow_mut()
            .insert(from_config.clone(), b"keychain credentials".to_vec());

        install_login_files(&from, &from_config, &to, &to_config, &keychain).unwrap();

        assert_eq!(
            std::fs::read(to.path().join(".credentials.json")).unwrap(),
            b"keychain credentials"
        );
        assert_eq!(*keychain.deleted.borrow(), vec![from_config, to_config]);
    }

    #[test]
    fn login_prefers_the_written_file_over_the_keychain() {
        let root = tempfile::tempdir().unwrap();
        let from = root.path().join("from");
        std::fs::create_dir(&from).unwrap();
        let to =
            thegn_core::fsperm::ensure_private_dir_beneath(root.path(), Path::new("to")).unwrap();
        let from_config = from.to_string_lossy().into_owned();
        let to_config = to.path().to_string_lossy().into_owned();
        std::fs::write(from.join(".credentials.json"), b"file credentials").unwrap();
        let keychain = FakeKeychain::default();
        keychain
            .items
            .borrow_mut()
            .insert(from_config.clone(), b"keychain credentials".to_vec());

        install_login_files(&from, &from_config, &to, &to_config, &keychain).unwrap();

        assert_eq!(
            std::fs::read(to.path().join(".credentials.json")).unwrap(),
            b"file credentials"
        );
        assert_eq!(*keychain.deleted.borrow(), vec![to_config]);
        assert!(keychain.items.borrow().contains_key(&from_config));
    }
}
