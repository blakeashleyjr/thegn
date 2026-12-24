//! Out-of-the-box agent integration inside a remote environment (THE-2714).
//!
//! After the provisioning steps that install coding agents, this removes
//! unusable host-generated MCP entries and seeds the everyday `thegn` skill
//! into the agent's user-level skill folder, independently of login sync:
//!
//! * **MCP.** Remove stale marked entries from carried settings, except pi,
//!   which receives the sandbox-resolved entries. A foreign entry of the same
//!   name, or a file that does not parse, is left untouched.
//! * **Skill.** `<agent home>/skills/thegn/SKILL.md`, written only when absent
//!   or an intact managed copy (the same proof `plan_seed` uses); a file the
//!   user wrote or edited is never replaced.
//!
//! Idempotent: every write compares first, so a re-provision, a snapshot
//! restore or a second open changes nothing. Best-effort: a failure is a
//! warning, never a failed provisioning step. A finished provisioning run is
//! not repeated on the next open, so a dropped provider call is retried here a
//! few times; a sandbox that stops answering ends the integration early.
//!
//! * **Hooks.** Claude's `~/.claude/settings.json` `Stop`/`Notification` groups
//!   and Codex's `notify` in `config.toml`, with the in-sandbox resolver as the
//!   command (a hook from the carried host settings is rewritten; a hook the
//!   user wrote is never touched).

use std::cell::Cell;
use std::time::Duration;

use thegn_core::mcp::wire::{self, WireFormat};
use thegn_core::skills::{self, SkillDocument};
use thegn_svc::provider::{Provider, ProviderAuthExpired};

use crate::agent::block_on_provider;

/// Where one agent keeps its MCP settings and user-level skills, relative to
/// the sandbox `$HOME`.
#[derive(Debug, PartialEq, Eq)]
struct RemoteLayout {
    /// `(settings file, format, container path)`; `None` for an agent with no
    /// MCP client.
    mcp: Option<(&'static str, WireFormat, &'static [&'static str])>,
    /// The user-level skills directory.
    skills: &'static str,
    /// Lifecycle hooks: `(file, kind)`; `None` where the agent has none.
    hooks: Option<(&'static str, HookKind)>,
}

/// How an agent's lifecycle hooks are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookKind {
    /// Claude `settings.json` hook groups.
    ClaudeJson,
    /// Codex top-level `notify` in `config.toml`.
    CodexNotify,
}

fn layout(agent: &str) -> Option<RemoteLayout> {
    // Agent names come from user config, where "Claude" means `claude`.
    Some(match agent.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => RemoteLayout {
            mcp: Some((".claude.json", WireFormat::Json, &["mcpServers"])),
            skills: ".claude/skills",
            hooks: Some((".claude/settings.json", HookKind::ClaudeJson)),
        },
        "codex" => RemoteLayout {
            mcp: Some((".codex/config.toml", WireFormat::Toml, &["mcp_servers"])),
            skills: ".codex/skills",
            hooks: Some((".codex/config.toml", HookKind::CodexNotify)),
        },
        "pi" => RemoteLayout {
            mcp: Some((".pi/agent/mcp.json", WireFormat::Json, &["mcpServers"])),
            skills: ".pi/agent/skills",
            hooks: None,
        },
        "hermes" => RemoteLayout {
            mcp: Some((".hermes/config.yaml", WireFormat::Yaml, &["mcp_servers"])),
            skills: ".hermes/skills",
            hooks: None,
        },
        _ => return None,
    })
}

/// The new text of a sandbox settings file after removing thegn-managed MCP
/// entries, or `None` when there is nothing to remove. `Err` for a foreign
/// entry or unparseable text.
fn without_thegn_settings(
    format: WireFormat,
    container: &[&str],
    body: &str,
) -> Result<Option<String>, String> {
    let (text, outcomes) =
        wire::apply_all(format, body, container, "", &[], true).map_err(|error| {
            if format == WireFormat::Toml {
                // toml_edit includes the offending source line in its diagnostic.
                "settings are not valid TOML".to_string()
            } else {
                error
            }
        })?;
    let changed = outcomes
        .iter()
        .any(|(_, outcome)| matches!(outcome, wire::WireOutcome::Removed));
    Ok(changed.then_some(text))
}

/// Merge the sandbox resolver entries into pi's MCP settings.
fn with_sandbox_thegn_settings(body: &str) -> Result<String, String> {
    wire::apply_all_pi(
        body,
        &["mcpServers"],
        wire::SANDBOX_COMMAND,
        wire::SANDBOX_PREFIX,
        false,
    )
    .map(|(text, _)| text)
}

fn pi_settings_update(existing: Option<&[u8]>) -> anyhow::Result<Option<String>> {
    let body = existing
        .map(|bytes| {
            String::from_utf8(bytes.to_vec())
                .map_err(|_| anyhow::anyhow!("pi MCP settings are not UTF-8"))
        })
        .transpose()?
        .unwrap_or_default();
    anyhow::ensure!(
        existing.is_none() || !body.trim().is_empty(),
        "pi MCP settings exist but are empty or whitespace-only; refusing to rewrite them"
    );
    let text = with_sandbox_thegn_settings(&body).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok((existing != Some(text.as_bytes())).then_some(text))
}

/// The new text of a sandbox hooks file, or `None` when already installed
/// exactly so. `Err` for a user-owned `notify`/hook container or bad syntax.
fn merged_hooks(kind: HookKind, body: &str) -> Result<Option<String>, String> {
    let (text, outcome) = match kind {
        HookKind::ClaudeJson => {
            let mut settings: serde_json::Value = if body.trim().is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_str(body).map_err(|e| format!("not valid JSON: {e}"))?
            };
            let o = wire::apply_sandbox_claude_hooks(&mut settings, false)?;
            (
                serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?,
                o,
            )
        }
        HookKind::CodexNotify => {
            let mut doc: toml_edit::DocumentMut = body
                .parse()
                .map_err(|_| "settings are not valid TOML".to_string())?;
            let o = wire::apply_sandbox_codex_notify(&mut doc, false)?;
            (doc.to_string(), o)
        }
    };
    Ok((outcome != wire::WireOutcome::Unchanged).then_some(text))
}

/// What to write for the skill given the sandbox file's current bytes: `None`
/// when a user-owned file or an intact current copy is there.
fn skill_to_write(existing: Option<&[u8]>, skill: &SkillDocument) -> Option<String> {
    let Some(bytes) = existing else {
        return Some(skills::render_managed(skill));
    };
    let managed = skills::inspect_managed(bytes)?;
    if managed.is_user_modified() || managed.marker.recorded_hash == skills::document_hash(skill) {
        return None;
    }
    Some(skills::render_managed(skill))
}

/// Probe for `$1`: exit 0 when it exists, 1 when verifiably absent, and 3 for
/// a dangling symlink, which `test -e` alone reports as absent (THE-3301).
const PROBE_SCRIPT: &str =
    "if test -e \"$1\"; then exit 0; elif test -L \"$1\"; then exit 3; else exit 1; fi";

/// Whether the probe says the file is there (`Ok(true)`) or verifiably absent
/// (`Ok(false)`). A dangling symlink is unreadable, not absent: writing to it
/// would create whatever file the link points at.
fn probe_outcome(path: &str, code: i32) -> anyhow::Result<bool> {
    match code {
        0 => Ok(true),
        1 => Ok(false),
        3 => anyhow::bail!("{path} is a dangling symlink; leaving it alone"),
        other => anyhow::bail!("cannot probe {path} (exit {other})"),
    }
}

/// Ceiling for one command. Every command here is instant, so a longer wait
/// means the sandbox stopped answering; the provider's own exec deadline
/// (31 minutes) is sized for package builds.
// mechanism: separates a hung sandbox from an instant command
const EXEC_DEADLINE: Duration = Duration::from_secs(120);

/// Ceiling for one file read or write: just above the HTTP providers' own
/// 10 minute transfer limit. The ssh-backed ones have no limit of their own.
// mechanism: backstop above the providers' own transfer limit
const TRANSFER_DEADLINE: Duration = Duration::from_secs(11 * 60);

/// Retries shared by the whole integration, so a sandbox that is gone costs a
/// few seconds and not a few seconds per file.
// mechanism: bounds the cost of a best-effort step
const RETRIES: u32 = 4;

/// Pause before a retry.
// mechanism: lets a dropped connection come back
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// A provider call that failed, as opposed to a file thegn refuses to edit:
/// only these are worth another attempt.
#[derive(Debug)]
struct CallFailed(anyhow::Error);

impl std::fmt::Display for CallFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for CallFailed {}

/// The sandbox being integrated, with the limits its calls run under.
struct Remote<'a> {
    provider: &'a Provider,
    id: &'a str,
    exec_deadline: Duration,
    transfer_deadline: Duration,
    retry_delay: Duration,
    retries_left: Cell<u32>,
    /// A call ran into its deadline; the rest would only hang as well.
    unresponsive: Cell<bool>,
}

impl<'a> Remote<'a> {
    fn new(provider: &'a Provider, id: &'a str) -> Self {
        Remote {
            provider,
            id,
            exec_deadline: EXEC_DEADLINE,
            transfer_deadline: TRANSFER_DEADLINE,
            retry_delay: RETRY_DELAY,
            retries_left: Cell::new(RETRIES),
            unresponsive: Cell::new(false),
        }
    }

    /// Run one provider call under `deadline`.
    fn call<T, Fut>(&self, deadline: Duration, f: impl FnOnce() -> Fut + Send) -> anyhow::Result<T>
    where
        T: Send,
        Fut: std::future::Future<Output = anyhow::Result<T>>,
    {
        let answer =
            block_on_provider(|| async move { Ok(tokio::time::timeout(deadline, f()).await.ok()) });
        match answer {
            Ok(Some(result)) => result.map_err(|e| CallFailed(e).into()),
            Ok(None) => {
                self.unresponsive.set(true);
                Err(CallFailed(anyhow::anyhow!(
                    "the sandbox did not answer within {}s",
                    deadline.as_secs()
                ))
                .into())
            }
            Err(e) => Err(e),
        }
    }

    /// Run a one-shot command. ssh-backed providers report a lost connection as
    /// exit 255 (or a negative code when ssh was killed), never the command's
    /// own answer.
    fn exec(&self, argv: &[String]) -> anyhow::Result<(i32, String)> {
        let (provider, id) = (self.provider, self.id);
        let (code, out) = self.call(self.exec_deadline, || async move {
            provider.run_exec(id, argv, None, &[]).await
        })?;
        if code == 255 || code < 0 {
            return Err(CallFailed(anyhow::anyhow!(
                "lost the sandbox connection (exit {code}): {}",
                out.trim()
            ))
            .into());
        }
        Ok((code, out))
    }

    /// Run `op`, repeating it after a failed provider call while retries last.
    /// A slow failure is not repeated: it would only cost the same wait again.
    /// `op` must re-read what it edits, so a repeat never writes stale text.
    fn retrying(&self, op: impl Fn() -> anyhow::Result<()>) -> anyhow::Result<()> {
        loop {
            let started = std::time::Instant::now();
            let error = match op() {
                Ok(()) => return Ok(()),
                Err(error) => error,
            };
            let retryable = error
                .downcast_ref::<CallFailed>()
                .is_some_and(|failed| !failed.0.is::<ProviderAuthExpired>());
            if !retryable
                || self.unresponsive.get()
                || self.retries_left.get() == 0
                || started.elapsed() >= self.exec_deadline
            {
                return Err(error);
            }
            self.retries_left.set(self.retries_left.get() - 1);
            tracing::debug!(target: "thegn::provider", id = %self.id, %error, "agent integration call failed; retrying");
            // Provisioning runs on its own thread, never on the event loop.
            std::thread::sleep(self.retry_delay);
        }
    }
}

/// Read a sandbox file: `Ok(None)` only when it is verifiably absent, so a
/// transient failure is an error and never mistaken for an empty file.
fn read_if_exists(remote: &Remote<'_>, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let argv = ["/bin/sh", "-c", PROBE_SCRIPT, "sh", path].map(String::from);
    let (code, _) = remote.exec(&argv)?;
    if !probe_outcome(path, code)? {
        return Ok(None);
    }
    let (provider, id) = (remote.provider, remote.id);
    let bytes = remote.call(remote.transfer_deadline, || async move {
        provider.read(id, path).await
    })?;
    Ok(Some(bytes))
}

/// The directory to create before writing `path`; `None` when there is nothing
/// to create (no directory part, or the parent is the filesystem root, which
/// `rsplit_once` reports as the empty string).
fn parent_dir(path: &str) -> Option<&str> {
    path.rsplit_once('/')
        .map(|(dir, _)| dir)
        .filter(|dir| !dir.is_empty())
}

fn mkdir_parent(remote: &Remote<'_>, path: &str) -> anyhow::Result<()> {
    let Some(dir) = parent_dir(path) else {
        return Ok(());
    };
    let argv = ["/bin/sh", "-c", "mkdir -p \"$1\"", "sh", dir].map(String::from);
    let (code, out) = remote.exec(&argv)?;
    anyhow::ensure!(code == 0, "mkdir {dir} (exit {code}): {}", out.trim());
    Ok(())
}

/// Write an owner-only file, creating its directory. Private like the login
/// files beside it: a settings file may hold account state.
fn write_settings(remote: &Remote<'_>, path: &str, text: &str) -> anyhow::Result<()> {
    mkdir_parent(remote, path)?;
    let (provider, id) = (remote.provider, remote.id);
    remote.call(remote.transfer_deadline, || async move {
        provider.write_private(id, path, text.as_bytes()).await
    })
}

fn remove_managed_settings(
    remote: &Remote<'_>,
    path: &str,
    format: WireFormat,
    container: &[&str],
) -> anyhow::Result<()> {
    let existing = read_if_exists(remote, path)?;
    let body = existing
        .map(|b| String::from_utf8(b).map_err(|_| anyhow::anyhow!("{path} is not UTF-8")))
        .transpose()?
        .unwrap_or_default();
    let cleaned =
        without_thegn_settings(format, container, &body).map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(text) = cleaned {
        write_settings(remote, path, &text)?;
    }
    Ok(())
}

fn wire_hooks(remote: &Remote<'_>, path: &str, kind: HookKind) -> anyhow::Result<()> {
    let existing = read_if_exists(remote, path)?;
    let body = existing
        .map(|b| String::from_utf8(b).map_err(|_| anyhow::anyhow!("{path} is not UTF-8")))
        .transpose()?
        .unwrap_or_default();
    if let Some(text) = merged_hooks(kind, &body).map_err(|e| anyhow::anyhow!("{e}"))? {
        write_settings(remote, path, &text)?;
    }
    Ok(())
}

fn seed_skill(remote: &Remote<'_>, path: &str, skill: &SkillDocument) -> anyhow::Result<()> {
    let existing = read_if_exists(remote, path)?;
    if let Some(text) = skill_to_write(existing.as_deref(), skill) {
        mkdir_parent(remote, path)?;
        let (provider, id) = (remote.provider, remote.id);
        remote.call(remote.transfer_deadline, || async move {
            provider.write(id, path, text.as_bytes()).await
        })?;
    }
    Ok(())
}

/// Integrate every known agent in `agents` inside the sandbox whose `$HOME` is
/// `home`. Pi receives resolver-based MCP entries; other agents have stale
/// marked entries removed. `seed_skills` mirrors `[skills] enabled`.
/// Best-effort: failures are warned, never returned.
pub(crate) fn integrate_sandbox_agents(
    provider: &Provider,
    id: &str,
    home: &str,
    workdir: &str,
    agents: &[String],
    seed_skills: bool,
    exec_env: &[(String, String)],
) {
    let remote = Remote::new(provider, id);
    integrate_with(&remote, home, workdir, agents, seed_skills, exec_env);
}

fn integrate_with(
    remote: &Remote<'_>,
    home: &str,
    workdir: &str,
    agents: &[String],
    seed_skills: bool,
    exec_env: &[(String, String)],
) {
    let home = home.trim_end_matches('/');
    let skill = if seed_skills {
        skills::SkillRegistry::embedded()
            .ok()
            .and_then(|r| r.get("thegn").cloned())
    } else {
        None
    };
    let mut done = std::collections::BTreeSet::new();
    for agent in agents {
        // `layout` ignores case, so the pi test below must as well: "Pi" from
        // user config would otherwise have its MCP entries removed.
        let is_pi = agent.trim().eq_ignore_ascii_case("pi");
        let Some(lay) = layout(agent) else {
            continue;
        };
        if !done.insert(lay.skills) {
            continue;
        }
        if let Some((rel, format, container)) = lay.mcp {
            let path = if is_pi {
                sandbox_pi_settings_path(home, workdir, exec_env)
            } else {
                format!("{home}/{rel}")
            };
            let result = if is_pi {
                remote.retrying(|| {
                    let existing = read_if_exists(remote, &path)?;
                    if let Some(text) = pi_settings_update(existing.as_deref())? {
                        write_settings(remote, &path, &text)?;
                    }
                    Ok(())
                })
            } else {
                remote.retrying(|| remove_managed_settings(remote, &path, format, container))
            };
            if let Err(e) = result {
                thegn_core::msg::warn(&format!(
                    "agent integration ({agent}): managed mcp update skipped: {e}"
                ));
            }
        }
        if let Some((rel, kind)) = lay.hooks
            && !remote.unresponsive.get()
            && let Err(e) = remote.retrying(|| wire_hooks(remote, &format!("{home}/{rel}"), kind))
        {
            thegn_core::msg::warn(&format!("agent integration ({agent}): hooks skipped: {e}"));
        }
        if let Some(skill) = &skill
            && !remote.unresponsive.get()
        {
            let path = format!("{home}/{}/{}/SKILL.md", lay.skills, skill.name);
            if let Err(e) = remote.retrying(|| seed_skill(remote, &path, skill)) {
                thegn_core::msg::warn(&format!("agent integration ({agent}): skill skipped: {e}"));
            }
        }
        if remote.unresponsive.get() {
            thegn_core::msg::warn(
                "agent integration: the sandbox stopped answering; skipping the rest",
            );
            break;
        }
    }
}

fn sandbox_pi_settings_path(home: &str, workdir: &str, exec_env: &[(String, String)]) -> String {
    let override_dir = exec_env
        .iter()
        .find(|(key, _)| key == "PI_CODING_AGENT_DIR")
        .map(|(_, value)| value.as_str())
        .filter(|value| !value.is_empty());
    let Some(dir) = override_dir else {
        return format!("{}/.pi/agent/mcp.json", home.trim_end_matches('/'));
    };
    let expanded = if dir == "~" {
        std::path::PathBuf::from(home)
    } else if let Some(rest) = dir.strip_prefix("~/") {
        std::path::Path::new(home).join(rest)
    } else {
        std::path::PathBuf::from(dir)
    };
    let directory = if expanded.is_absolute() {
        expanded
    } else {
        std::path::Path::new(workdir).join(expanded)
    };
    directory.join("mcp.json").to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;

    fn thegn_skill() -> SkillDocument {
        skills::SkillRegistry::embedded()
            .unwrap()
            .get("thegn")
            .unwrap()
            .clone()
    }

    /// `(path, body)` of every file written to a [`fake_sandbox`].
    type Writes = Arc<Mutex<Vec<(String, String)>>>;

    /// A Sprites 2 API on loopback whose sandbox starts with no files. `answer`
    /// gets the 0-based exec number and may replace the reply (`None` = answer
    /// normally). Returns the provider, the writes and the number of execs.
    fn fake_sandbox(
        answer: impl Fn(usize) -> Option<FakeExec> + Send + Sync + 'static,
    ) -> (Provider, Writes, Arc<AtomicUsize>) {
        use axum::extract::Query;
        use axum::http::StatusCode;
        use axum::routing::{post, put};

        let writes = Arc::new(Mutex::new(Vec::new()));
        let execs = Arc::new(AtomicUsize::new(0));
        let (written, counted) = (writes.clone(), execs.clone());
        let answer = Arc::new(answer);
        let exec = move |body: String| {
            let (counted, answer) = (counted.clone(), answer.clone());
            async move {
                let reply = answer(counted.fetch_add(1, Ordering::SeqCst));
                let code = match reply {
                    Some(FakeExec::Status(status)) => return (status, String::new()),
                    Some(FakeExec::Exit(code)) => code,
                    Some(FakeExec::Hang) => std::future::pending().await,
                    // The probe reports every file absent; `mkdir` succeeds.
                    None if body.contains("test -e") => 1,
                    None => 0,
                };
                let event = serde_json::json!({ "type": "exec", "exit_status": code });
                (StatusCode::OK, format!("{event}\n"))
            }
        };
        let write = move |Query(query): Query<std::collections::HashMap<String, String>>,
                          body: String| {
            let written = written.clone();
            async move {
                written.lock().unwrap().push((query["path"].clone(), body));
                StatusCode::OK
            }
        };
        let app = axum::Router::new()
            .route("/v1/sprites/{id}/exec", post(exec))
            .route("/v1/sprites/{id}/fs/write", put(write));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            crate::agent::provider_runtime().unwrap().block_on(async {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(listener, app).await.unwrap();
            });
        });
        let sprites = thegn_svc::provider::SpritesProvider::new(
            &format!("http://{address}/v1"),
            "token",
            "sandbox",
        )
        .with_api_version(2);
        (Provider::Sprites(sprites), writes, execs)
    }

    enum FakeExec {
        Status(axum::http::StatusCode),
        Exit(i32),
        Hang,
    }

    fn fast_remote(provider: &Provider) -> Remote<'_> {
        Remote {
            retry_delay: Duration::from_millis(1),
            ..Remote::new(provider, "sandbox")
        }
    }

    fn integrate(remote: &Remote<'_>, agents: &[&str], seed_skills: bool) {
        let agents: Vec<String> = agents.iter().map(ToString::to_string).collect();
        integrate_with(remote, "/home/u", "/w", &agents, seed_skills, &[]);
    }

    #[test]
    fn pi_named_in_any_case_gets_its_mcp_entries() {
        // "Pi" matched the pi layout but took the branch that removes entries.
        let (provider, writes, _) = fake_sandbox(|_| None);
        integrate(&fast_remote(&provider), &[" Pi "], false);
        let writes = writes.lock().unwrap();
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert_eq!(writes[0].0, "/home/u/.pi/agent/mcp.json");
        assert!(writes[0].1.contains("thegn-serve"), "{writes:?}");
    }

    #[test]
    fn a_dropped_provider_call_is_retried() {
        // The run is marked provisioned afterwards, so without a retry one
        // dropped call left the agent unwired for the sandbox's whole life.
        for failure in [
            || FakeExec::Status(axum::http::StatusCode::BAD_GATEWAY),
            || FakeExec::Exit(255),
        ] {
            let (provider, writes, _) = fake_sandbox(move |n| (n == 0).then(failure));
            integrate(&fast_remote(&provider), &["pi"], false);
            assert_eq!(writes.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn retries_are_bounded_across_the_whole_integration() {
        let (provider, writes, execs) = fake_sandbox(|_| Some(FakeExec::Exit(255)));
        integrate(&fast_remote(&provider), &["claude", "codex", "pi"], true);
        // Eight files, each probed once, plus the shared retries.
        assert_eq!(execs.load(Ordering::SeqCst), 8 + RETRIES as usize);
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn a_refused_file_is_not_retried() {
        // Exit 3 is the probe's "dangling symlink" answer, not a lost call.
        let (provider, _, execs) = fake_sandbox(|_| Some(FakeExec::Exit(3)));
        integrate(&fast_remote(&provider), &["pi"], false);
        assert_eq!(execs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_hung_sandbox_ends_the_integration_at_the_first_deadline() {
        // Each call used to wait out the 31 minute exec deadline, per file.
        let (provider, writes, execs) = fake_sandbox(|_| Some(FakeExec::Hang));
        let remote = Remote {
            exec_deadline: Duration::from_millis(500),
            ..fast_remote(&provider)
        };
        let started = std::time::Instant::now();
        integrate(&remote, &["claude", "codex", "pi"], true);
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(remote.unresponsive.get());
        assert!(execs.load(Ordering::SeqCst) <= 1);
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn every_installable_agent_has_a_layout_and_pi_mcp_path() {
        for kind in ["claude", "claude-code", "codex", "pi", "hermes"] {
            assert!(layout(kind).is_some(), "{kind}");
        }
        assert!(layout("gemini").is_none());
        assert_eq!(
            layout("pi").unwrap().mcp,
            Some((".pi/agent/mcp.json", WireFormat::Json, &["mcpServers"][..]))
        );
        let (rel, format, container) = layout("hermes").unwrap().mcp.unwrap();
        assert_eq!(
            (rel, format, container),
            (
                ".hermes/config.yaml",
                WireFormat::Yaml,
                &["mcp_servers"][..]
            )
        );
    }

    #[test]
    fn layout_matches_agent_names_case_insensitively() {
        // THE-3301: "Claude" from user config used to get no integration.
        for kind in ["Claude", "CLAUDE", " Claude-Code ", "Codex", "PI", "Hermes"] {
            let lower = kind.trim().to_ascii_lowercase();
            assert_eq!(layout(kind), layout(&lower), "{kind}");
            assert!(layout(kind).is_some(), "{kind}");
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test-only: runs the platform probe on a temp dir, no event loop"
    )]
    fn run_probe(path: &std::path::Path) -> Option<i32> {
        let mut command = crate::platform::gate_test_shell(PROBE_SCRIPT)?;
        command.arg("sh").arg(path);
        command.status().unwrap().code()
    }

    #[test]
    fn probe_refuses_a_dangling_symlink_instead_of_calling_it_absent() {
        // THE-3301: `test -e` alone reported a dangling link as absent, so the
        // write went through the link and created its target.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("present");
        std::fs::write(&file, "x").unwrap();
        let link = dir.path().join("dangling");
        let missing = dir.path().join("nowhere");
        if !crate::platform::private_fs::symlink_for_test(&missing.to_string_lossy(), &link)
            .unwrap()
        {
            return;
        }
        let live = dir.path().join("live-link");
        if !crate::platform::private_fs::symlink_for_test(&file.to_string_lossy(), &live).unwrap() {
            return;
        }

        let Some(present) = run_probe(&file) else {
            return;
        };
        let Some(link_present) = run_probe(&live) else {
            return;
        };
        let Some(absent) = run_probe(&dir.path().join("missing")) else {
            return;
        };
        let Some(dangling) = run_probe(&link) else {
            return;
        };
        assert!(probe_outcome("p", present).unwrap());
        assert!(probe_outcome("p", link_present).unwrap());
        assert!(!probe_outcome("p", absent).unwrap());
        let err = probe_outcome("p", dangling).unwrap_err();
        assert!(err.to_string().contains("dangling symlink"), "{err}");
    }

    #[test]
    fn managed_mcp_entries_are_removed_and_user_settings_are_preserved() {
        for (format, container, host, user_setting) in [
            (
                WireFormat::Json,
                &["mcpServers"][..],
                "{\"theme\":\"dark\"}",
                "\"theme\": \"dark\"",
            ),
            (
                WireFormat::Toml,
                &["mcp_servers"][..],
                "model = \"x\"\n",
                "model = \"x\"",
            ),
            (
                WireFormat::Yaml,
                &["mcp_servers"][..],
                "model: x\n",
                "model: x",
            ),
        ] {
            let first = wire::apply_all(
                format,
                host,
                container,
                wire::SANDBOX_COMMAND,
                wire::SANDBOX_PREFIX,
                false,
            )
            .unwrap()
            .0;
            let cleaned = without_thegn_settings(format, container, &first)
                .unwrap()
                .unwrap();
            assert!(!cleaned.contains("thegn-serve"), "{cleaned}");
            assert!(!cleaned.contains("x-thegn-managed"), "{cleaned}");
            assert_eq!(
                without_thegn_settings(format, container, &cleaned).unwrap(),
                None,
                "second cleanup is a no-op ({format:?})"
            );
            assert!(cleaned.contains(user_setting), "{cleaned}");
        }
    }

    #[test]
    fn sandbox_pi_entries_are_marked_idempotent_and_preserve_user_entries() {
        let user = r#"{"mcpServers":{"git":{"command":"git-mcp"}}}"#;
        let first = with_sandbox_thegn_settings(user).unwrap();
        assert!(first.contains("git-mcp"));
        assert!(first.contains("thegn-serve"));
        assert!(first.contains("x-thegn-managed"));
        let parsed: serde_json::Value = serde_json::from_str(&first).unwrap();
        for (key, command_arg) in [("thegn", "proxy"), ("thegn-serve", "serve")] {
            let server = &parsed["mcpServers"][key];
            assert_eq!(server["command"], wire::SANDBOX_COMMAND);
            assert_eq!(
                server["args"],
                serde_json::json!([
                    wire::SANDBOX_PREFIX[0],
                    wire::SANDBOX_PREFIX[1],
                    wire::SANDBOX_PREFIX[2],
                    "mcp",
                    command_arg
                ])
            );
        }
        assert_eq!(with_sandbox_thegn_settings(&first).unwrap(), first);
        let foreign = r#"{"mcpServers":{"thegn":{"command":"mine"}}}"#;
        assert!(with_sandbox_thegn_settings(foreign).is_err());
        assert!(with_sandbox_thegn_settings("{ nope").is_err());
    }

    #[test]
    fn sandbox_pi_settings_distinguish_missing_invalid_and_already_wired_files() {
        let first = pi_settings_update(None).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&first).unwrap();
        assert!(parsed["mcpServers"].get("thegn").is_some());
        assert!(parsed["mcpServers"].get("thegn-serve").is_some());

        let first_bytes = first.as_bytes();
        assert_eq!(pi_settings_update(Some(first_bytes)).unwrap(), None);
        for invalid in [
            &b""[..],
            &b" \n\t"[..],
            &b" { invalid bytes"[..],
            &[0xff][..],
        ] {
            assert!(pi_settings_update(Some(invalid)).is_err());
        }
    }

    #[test]
    fn sandbox_pi_settings_path_resolves_override_like_pi() {
        let env = vec![(
            "PI_CODING_AGENT_DIR".to_string(),
            "~/pi-profile".to_string(),
        )];
        assert_eq!(
            sandbox_pi_settings_path("/home/sandbox", "/repo", &env),
            "/home/sandbox/pi-profile/mcp.json"
        );
        let relative = vec![("PI_CODING_AGENT_DIR".to_string(), ".pi/custom".to_string())];
        assert_eq!(
            sandbox_pi_settings_path("/home/sandbox", "/repo", &relative),
            "/repo/.pi/custom/mcp.json"
        );
        let default = Vec::new();
        assert_eq!(
            sandbox_pi_settings_path("/home/sandbox", "/repo", &default),
            "/home/sandbox/.pi/agent/mcp.json"
        );
    }

    #[test]
    fn cleanup_without_managed_entries_does_not_rewrite_settings() {
        for (format, container, body) in [
            (
                WireFormat::Json,
                &["mcpServers"][..],
                "{\"theme\":\"dark\"}",
            ),
            (WireFormat::Toml, &["mcp_servers"][..], "model = \"x\"\n"),
            (WireFormat::Yaml, &["mcp_servers"][..], "model: x\n"),
        ] {
            assert_eq!(
                without_thegn_settings(format, container, body).unwrap(),
                None,
                "clean settings stay untouched ({format:?})"
            );
        }
    }

    #[test]
    fn remote_cleanup_removes_host_entries_and_refuses_foreign_ones() {
        let (host, _) = wire::apply_all(
            WireFormat::Json,
            "{}",
            &["mcpServers"],
            "/home/u/.nix-profile/bin/thegn",
            &[],
            false,
        )
        .unwrap();
        let fixed = without_thegn_settings(WireFormat::Json, &["mcpServers"], &host)
            .unwrap()
            .unwrap();
        assert!(!fixed.contains("thegn"), "{fixed}");
        let foreign = "{\"mcpServers\":{\"thegn\":{\"command\":\"mine\"}}}";
        // A foreign `thegn` entry (no marker) is never removed.
        assert_eq!(
            without_thegn_settings(WireFormat::Json, &["mcpServers"], foreign),
            Ok(None)
        );
        assert!(without_thegn_settings(WireFormat::Json, &["mcpServers"], "{ nope").is_err());
    }

    #[test]
    fn malformed_codex_settings_errors_do_not_include_source_text() {
        let secret = "synthetic-secret-7f31";
        let malformed = format!("token = \"{secret}\"\ninvalid = [\n");

        let cleanup_error = without_thegn_settings(WireFormat::Toml, &["mcp_servers"], &malformed)
            .expect_err("malformed settings must be rejected");
        assert!(!cleanup_error.contains(secret));

        let hooks_error = merged_hooks(HookKind::CodexNotify, &malformed)
            .expect_err("malformed settings must be rejected");
        assert!(!hooks_error.contains(secret));
    }

    #[test]
    fn sandbox_hooks_are_idempotent_rewrite_host_paths_and_spare_user_notify() {
        let first = merged_hooks(HookKind::ClaudeJson, "").unwrap().unwrap();
        assert!(first.contains("x-thegn-managed") && !first.contains("/home/"));
        assert_eq!(merged_hooks(HookKind::ClaudeJson, &first), Ok(None));
        let mut host: serde_json::Value = serde_json::json!({});
        wire::apply_claude_hooks(&mut host, "/home/u/thegn", false).unwrap();
        let fixed = merged_hooks(HookKind::ClaudeJson, &host.to_string())
            .unwrap()
            .unwrap();
        assert!(!fixed.contains("/home/u"), "{fixed}");
        let toml = merged_hooks(HookKind::CodexNotify, "model = \"x\"\n")
            .unwrap()
            .unwrap();
        assert!(toml.contains("notify") && toml.contains("model"));
        assert_eq!(merged_hooks(HookKind::CodexNotify, &toml), Ok(None));
        assert!(merged_hooks(HookKind::CodexNotify, "notify = [\"mine\"]\n").is_err());
        assert!(layout("pi").unwrap().hooks.is_none());
    }

    #[test]
    fn parent_dir_of_a_root_level_file_is_nothing_to_create() {
        // `$HOME=/` yields `/.claude.json`; `mkdir -p ""` would fail the write.
        assert_eq!(parent_dir("/.claude.json"), None);
        assert_eq!(parent_dir("bare"), None);
        assert_eq!(parent_dir("/home/u/.claude.json"), Some("/home/u"));
    }

    #[test]
    fn skill_is_written_once_and_never_over_a_user_file() {
        let skill = thegn_skill();
        let first = skill_to_write(None, &skill).expect("absent -> write");
        assert!(first.contains("thegn_managed: true"));
        assert_eq!(skill_to_write(Some(first.as_bytes()), &skill), None);
        assert_eq!(skill_to_write(Some(b"my own skill"), &skill), None);
        let edited = first.replace("everyday", "my edited");
        if edited != first {
            assert_eq!(skill_to_write(Some(edited.as_bytes()), &skill), None);
        }
    }
}
