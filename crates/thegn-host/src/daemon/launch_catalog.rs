//! The remote-client projection and invocation of the TUI launch-menu picker.
//!
//! Catalog reads only inspect the admitted config snapshot, and project ONLY
//! the picker's labels: an entry's id, kind, a redacted description and
//! whether it can launch. A configured command line, its environment, an
//! agent's secret references and a preset's member commands are never in the
//! reply, so a READ token learns the names a user would see in the TUI picker
//! and nothing that runs.
//!
//! A launch is an explicit **Exec**-scoped request and delegates to the TUI's
//! existing launch resolver, so presets, agents, tools and shell keep one
//! command-resolution path. Clients send only opaque catalog ids; executable
//! argv and env remain daemon-owned, and the only environment a client may add
//! is the terminal-identity allowlist.
//!
//! # Why Exec, and how it compares with `sessions.open`
//!
//! `launch.open` runs a command the daemon's own config names, chosen by id.
//! `launch.preset` and `tools.run` (the existing verbs of the same power) are
//! Exec, so this row is too. A raw `sessions.open` takes a caller-supplied
//! argv at WRITE scope, which is strictly more power (any program, any
//! arguments) than the Exec row grants: today a write token already is
//! arbitrary command execution, so requiring Exec here does not lower a bar,
//! it keeps the narrower capability from being reachable with less than the
//! existing configured-command verbs. Tightening raw `sessions.open` to Exec
//! is a separate, breaking decision for the owner; it is deliberately not made
//! here.

use thegn_core::config::Config;
use thegn_svc::control::{
    ControlError, ControlResult, LaunchCatalogEntry, LaunchCatalogReply, LaunchOpenReply,
    LaunchOpenReq, SessionInfo,
};

use super::service::DaemonService;

/// A configured label can be free text a user pasted a token into; the
/// picker shows it, a remote read token gets it scrubbed.
fn redact(text: &str) -> String {
    thegn_core::log_redact::redact_text_line(text)
}

fn catalog(config: &Config) -> LaunchCatalogReply {
    catalog_with_style(config, crate::caps::agent_glyph_style())
}

fn catalog_with_style(
    config: &Config,
    glyph_style: thegn_core::theme::AgentGlyphStyle,
) -> LaunchCatalogReply {
    let mut entries = Vec::new();
    for preset in &config.presets {
        let name = preset.name.trim();
        if name.is_empty() {
            continue;
        }
        let description = redact(preset.description.trim());
        let label = if description.is_empty() {
            format!("{name}  (preset)")
        } else {
            format!("{name}  (preset) — {description}")
        };
        entries.push(LaunchCatalogEntry {
            id: format!("preset:{name}"),
            label,
            kind: "preset".into(),
            description,
            launchable: !preset
                .resolved_commands(&config.agents, &config.tools)
                .is_empty(),
        });
    }
    for agent in &config.agents {
        let name = agent.name.trim();
        if name.is_empty() || name == "shell" {
            continue;
        }
        entries.push(LaunchCatalogEntry {
            id: format!("agent:{name}"),
            label: format!(
                "{} {name}",
                thegn_core::theme::agent_glyph(name, glyph_style)
            ),
            kind: "agent".into(),
            description: String::new(),
            launchable: true,
        });
    }
    for tool in &config.tools {
        let name = tool.name.trim();
        if name.is_empty() || name == "shell" {
            continue;
        }
        let shadowed = config.agents.iter().any(|agent| agent.name == name);
        entries.push(LaunchCatalogEntry {
            id: format!("tool:{name}"),
            label: format!(
                "{} {name}",
                thegn_core::theme::agent_glyph(name, glyph_style)
            ),
            kind: "tool".into(),
            description: String::new(),
            // `agent::choices` contains the name, and its resolver prefers an
            // agent on a duplicate. The TUI cannot select the shadowed tool.
            launchable: !shadowed,
        });
    }
    entries.push(LaunchCatalogEntry {
        id: "shell".into(),
        label: format!(
            "{} shell",
            thegn_core::theme::agent_glyph("shell", glyph_style)
        ),
        kind: "shell".into(),
        description: "Interactive login shell".into(),
        launchable: true,
    });
    LaunchCatalogReply { entries }
}

fn validate_client_env(env: &[(String, String)]) -> ControlResult<()> {
    if let Some((key, _)) = env
        .iter()
        .find(|(key, _)| !thegn_svc::control::SESSION_PROGRAM_ENV_ALLOWLIST.contains(&key.as_str()))
    {
        return Err(ControlError::InvalidArgument(format!(
            "environment variable {key} may not be set on a daemon-configured launch (allowed: {})",
            thegn_svc::control::SESSION_PROGRAM_ENV_ALLOWLIST.join(", ")
        )));
    }
    Ok(())
}

impl DaemonService {
    pub(crate) async fn native_launch_catalog(&self) -> ControlResult<LaunchCatalogReply> {
        let snapshot = (*self.config).clone();
        tokio::task::spawn_blocking(move || {
            let fresh =
                crate::config_source::fresh(&snapshot).map_err(ControlError::FailedPrecondition)?;
            Ok(catalog(fresh.as_ref().unwrap_or(&snapshot)))
        })
        .await
        .map_err(|error| ControlError::Internal(anyhow::anyhow!("launch catalog task: {error}")))?
    }

    pub(crate) async fn native_launch_open(
        &self,
        req: LaunchOpenReq,
    ) -> ControlResult<LaunchOpenReply> {
        validate_client_env(&req.env)?;
        if req.worktree.trim().is_empty() || !std::path::Path::new(&req.worktree).is_absolute() {
            return Err(ControlError::InvalidArgument(
                "launch.open requires an absolute worktree path".into(),
            ));
        }
        self.confine_worktree(&req.worktree).await?;

        let snapshot = (*self.config).clone();
        let worktree = req.worktree.clone();
        let id = req.id.clone();
        let apply = tokio::task::spawn_blocking(move || {
            let fresh =
                crate::config_source::fresh(&snapshot).map_err(ControlError::FailedPrecondition)?;
            let config = fresh.as_ref().unwrap_or(&snapshot);
            let request = request_for_id(config, &id)?;
            let resolved = crate::handlers::launch::resolve(
                config,
                worktree.clone(),
                &worktree,
                request,
                crate::perf_timing::PaneRequestId::next(),
            );
            if !resolved.warnings.is_empty() {
                return Err(ControlError::FailedPrecondition(format!(
                    "launch could not be resolved: {}",
                    resolved.warnings.join("; ")
                )));
            }
            if resolved.specs.is_empty() {
                return Err(ControlError::FailedPrecondition(
                    "launch entry resolved to no commands".into(),
                ));
            }
            Ok(resolved)
        })
        .await
        .map_err(|error| {
            ControlError::Internal(anyhow::anyhow!("launch resolve task: {error}"))
        })??;

        let split = apply.split;
        let mut sessions: Vec<SessionInfo> = Vec::with_capacity(apply.specs.len());
        for launch in apply.specs {
            match self.open_resolved_launch(launch, &req).await {
                Ok(session) => sessions.push(session),
                Err(error) => {
                    for opened in &sessions {
                        if let Err(cleanup_error) =
                            thegn_svc::control::ControlApi::kill(self, &opened.id).await
                        {
                            tracing::warn!(target: "thegn::daemon", session = %opened.id, %cleanup_error, "failed to roll back partial launch.open");
                        }
                    }
                    return Err(error);
                }
            }
        }
        Ok(LaunchOpenReply { sessions, split })
    }

    /// Open one launch this daemon resolved. A credentials file the launch owns
    /// passes to the session: dropping it with the launch would delete it before
    /// the sandbox reads it. A failed open still deletes it.
    async fn open_resolved_launch(
        &self,
        launch: crate::agent::LaunchSpec,
        req: &LaunchOpenReq,
    ) -> ControlResult<SessionInfo> {
        let mut env = launch.env;
        env.extend(req.env.iter().cloned());
        let secret_env_file = launch.secret_env_file;
        let spec = thegn_svc::control::OpenSpec {
            argv: launch.argv,
            cwd: launch.cwd.map(|path| path.to_string_lossy().into_owned()),
            env,
            rows: req.rows,
            cols: req.cols,
            worktree: Some(req.worktree.clone()),
            already_capped: true,
            secret_env_file_path: secret_env_file
                .as_ref()
                .map(|owner| owner.path().to_string_lossy().into_owned()),
            ..Default::default()
        };
        let session = thegn_svc::control::ControlApi::open(self, spec).await?;
        if let Some(owner) = secret_env_file {
            owner.disarm();
        }
        Ok(session)
    }
}

fn request_for_id(
    config: &Config,
    id: &str,
) -> ControlResult<crate::handlers::launch::LaunchRequest> {
    use crate::handlers::launch::LaunchRequest;

    if let Some(name) = id.strip_prefix("preset:") {
        return config
            .presets
            .iter()
            .find(|preset| preset.name.trim() == name)
            .cloned()
            .map(LaunchRequest::Preset)
            .ok_or_else(|| ControlError::NotFound(format!("unknown launch catalog id `{id}`")));
    }
    if let Some(name) = id.strip_prefix("agent:") {
        if name == "shell" {
            return Err(ControlError::NotFound(format!(
                "unknown launch catalog id `{id}`"
            )));
        }
        return config
            .agents
            .iter()
            .any(|entry| entry.name.trim() == name)
            .then(|| LaunchRequest::Choice(name.to_owned()))
            .ok_or_else(|| ControlError::NotFound(format!("unknown launch catalog id `{id}`")));
    }
    if let Some(name) = id.strip_prefix("tool:") {
        if name == "shell" {
            return Err(ControlError::NotFound(format!(
                "unknown launch catalog id `{id}`"
            )));
        }
        return config
            .tools
            .iter()
            .any(|entry| entry.name.trim() == name)
            .then(|| LaunchRequest::Choice(name.to_owned()))
            .filter(|_| !config.agents.iter().any(|entry| entry.name.trim() == name))
            .ok_or_else(|| ControlError::NotFound(format!("unknown launch catalog id `{id}`")));
    }
    if id == "shell" {
        // Not a `Choice`: opening a shell pane is not a choice of agent, so it
        // must not replace the one the worktree remembers.
        return Ok(LaunchRequest::Preset(thegn_core::config::Preset {
            name: "shell".into(),
            commands: vec!["shell".into()],
            mode: thegn_core::config::PresetMode::Tabs,
            ..Default::default()
        }));
    }
    Err(ControlError::NotFound(format!(
        "unknown launch catalog id `{id}`"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str, command: &str) -> thegn_core::config::NamedCommand {
        thegn_core::config::NamedCommand {
            name: name.into(),
            command: command.into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: None,
            drawer_cwd: None,
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
        }
    }

    #[test]
    fn catalog_projects_tui_presets_agents_tools_and_shell_in_picker_order() {
        let config = Config {
            presets: vec![thegn_core::config::Preset {
                name: "dev".into(),
                description: "work session".into(),
                commands: vec!["codex".into()],
                ..Default::default()
            }],
            agents: vec![named("codex", "codex")],
            tools: vec![named("lazygit", "lazygit")],
            ..Default::default()
        };
        let reply = catalog_with_style(&config, thegn_core::theme::AgentGlyphStyle::Letter);
        assert_eq!(
            reply
                .entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["preset:dev", "agent:codex", "tool:lazygit", "shell"]
        );
        assert_eq!(reply.entries[0].description, "work session");
        assert!(reply.entries.iter().all(|entry| entry.launchable));
    }

    #[test]
    fn ids_resolve_only_against_current_config_and_shadowed_tools_are_not_launchable() {
        let config = Config {
            agents: vec![named("same", "agent")],
            tools: vec![named("same", "tool")],
            ..Default::default()
        };
        assert!(request_for_id(&config, "agent:same").is_ok());
        assert!(request_for_id(&config, "tool:same").is_err());
        assert!(request_for_id(&config, "agent:missing").is_err());
        assert!(
            !catalog_with_style(&config, thegn_core::theme::AgentGlyphStyle::Letter).entries[1]
                .launchable
        );
    }

    #[test]
    fn client_environment_uses_the_session_program_allowlist() {
        assert!(validate_client_env(&[("TERM".into(), "xterm-256color".into())]).is_ok());
        let error = validate_client_env(&[("PATH".into(), "/tmp".into())]).unwrap_err();
        assert!(matches!(error, ControlError::InvalidArgument(_)));
    }

    #[test]
    fn the_catalog_never_carries_a_command_line_an_env_value_or_a_pasted_secret() {
        let mut agent = named("codex", "codex --api-key sk-live-COMMAND-SECRET-1234");
        agent
            .env
            .insert("OPENAI_API_KEY".into(), "sk-ENV-SECRET-5678".into());
        let config = Config {
            presets: vec![thegn_core::config::Preset {
                name: "dev".into(),
                description: "start it with TOKEN=ghp_DESCRIPTION-SECRET-9999 set".into(),
                commands: vec!["codex".into()],
                ..Default::default()
            }],
            agents: vec![agent],
            tools: vec![named("lazygit", "lazygit --token ghp_TOOL-SECRET-0000")],
            ..Default::default()
        };
        let reply = catalog_with_style(&config, thegn_core::theme::AgentGlyphStyle::Letter);
        let wire = serde_json::to_string(&reply).unwrap();
        for secret in [
            "COMMAND-SECRET",
            "ENV-SECRET",
            "DESCRIPTION-SECRET",
            "TOOL-SECRET",
            "--api-key",
            "OPENAI_API_KEY",
        ] {
            assert!(!wire.contains(secret), "{secret} leaked: {wire}");
        }
        // The names a picker shows are still there.
        assert!(wire.contains("preset:dev") && wire.contains("agent:codex"));
    }

    #[test]
    fn launch_open_needs_exec_and_a_catalog_id_names_only_configured_entries() {
        use thegn_proto::control::{Scope, Verb, required_scope};
        assert_eq!(required_scope(Verb::LaunchOpen), Scope::Exec);
        assert_eq!(required_scope(Verb::LaunchCatalog), Scope::Read);
        let config = Config {
            agents: vec![named("codex", "codex")],
            ..Default::default()
        };
        // A raw command line, a path and an option are not catalog ids.
        for bad in [
            "rm -rf /",
            "/bin/sh",
            "agent:codex --yolo",
            "agent:",
            "preset:missing",
            "",
            "SHELL",
        ] {
            assert!(
                matches!(request_for_id(&config, bad), Err(ControlError::NotFound(_))),
                "{bad:?}"
            );
        }
        assert!(request_for_id(&config, "agent:codex").is_ok());
        assert!(request_for_id(&config, "shell").is_ok());
        // The graphical client reads these words to tell a missing tool from an
        // unregistered worktree (`not_launchable` in its `live/programs.rs`).
        let no_tools = Config {
            tools: Vec::new(),
            ..Default::default()
        };
        assert_eq!(
            request_for_id(&no_tools, "tool:editor")
                .err()
                .map(|e| e.to_string())
                .as_deref(),
            Some("not found: unknown launch catalog id `tool:editor`")
        );
    }

    /// THE-4605: remote panes open the `shell` entry, so it must resolve to the
    /// plain shell without recording a remembered agent (a `Choice` records).
    #[test]
    fn the_shell_entry_is_one_plain_shell_that_records_no_agent() {
        use thegn_core::config_presets::PresetCommand;
        let Ok(crate::handlers::launch::LaunchRequest::Preset(preset)) =
            request_for_id(&Config::default(), "shell")
        else {
            panic!("the shell entry resolves as a non-recording preset");
        };
        assert_eq!(
            preset.resolved_commands(&[], &[]),
            vec![PresetCommand::Shell]
        );
    }

    /// THE-4605: `launch.open` used to drop the credentials file with the launch,
    /// deleting it as soon as the open returned. The session owns it now.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_opened_launch_keeps_its_credentials_file_until_the_session_ends() {
        use std::os::unix::fs::PermissionsExt;

        async fn wait_until_gone(path: &std::path::Path) {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while path.exists() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }

        let state = crate::testenv::IsolatedState::new();
        let secret_dir = state.state_home().join("thegn/run/sandbox-env");
        std::fs::create_dir_all(&secret_dir).unwrap();
        std::fs::set_permissions(&secret_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        // The shape the resolver returns: the argv names the file and the spec
        // carries its owner.
        let launch = |name: &str, command: &[&str]| {
            let path = secret_dir.join(name);
            std::fs::write(&path, "API_KEY=fixture\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let owner = thegn_core::sandbox::SecretEnvFile::adopt_private_path(path.clone())
                .expect("private fixture file");
            let mut argv: Vec<String> = command.iter().map(|arg| (*arg).to_string()).collect();
            argv.push(format!("EnvironmentFile={}", path.display()));
            let spec = crate::agent::LaunchSpec {
                argv,
                cwd: None,
                env: Vec::new(),
                secret_env_file: Some(owner),
                backend: "systemd".into(),
                warnings: Vec::new(),
                degraded: false,
                remote: false,
                provider_sandbox: false,
            };
            (path, spec)
        };
        let req = LaunchOpenReq {
            id: "agent:worker".into(),
            worktree: state.root().to_string_lossy().into_owned(),
            rows: 24,
            cols: 80,
            env: Vec::new(),
        };
        let (svc, _events) =
            crate::daemon::service::tests::service_with_config(0, Config::default());

        // The child runs until the test releases it, so a file missing after the
        // open was deleted by the open itself.
        let release = state.root().join("release-child");
        let script = format!(
            "while [ ! -e '{}' ]; do sleep 0.02; done",
            release.display()
        );
        let (path, spec) = launch("launch-live.env", &["/bin/sh", "-c", script.as_str()]);
        let session = svc
            .open_resolved_launch(spec, &req)
            .await
            .expect("the launch opens");
        assert_eq!(session.honoured, vec!["secret_env_file_path"]);
        assert!(path.exists(), "a live session keeps its credentials file");
        std::fs::write(&release, "").unwrap();
        wait_until_gone(&path).await;
        assert!(!path.exists(), "the end of the session removes the file");

        let (path, spec) = launch("launch-failed.env", &["/no/such/thegn-test-program"]);
        svc.open_resolved_launch(spec, &req)
            .await
            .expect_err("a missing program fails the open");
        wait_until_gone(&path).await;
        assert!(!path.exists(), "a failed open removes the file");
        svc.shutdown_sessions().await;
    }
}
