//! Borrowed command intent. Only Static bypasses existing startup/configuration.
//! SourceInspection and Recovery are descriptive tags, not purity guarantees.
use crate::{Command, cmd};
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CommandIntent<'a> {
    Static(StaticIntent<'a>),
    /// A configured command whose state database access must never write.
    StateReadOnly,
    SourceInspection,
    Recovery,
    Configured,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StaticIntent<'a> {
    Completions {
        shell: &'a clap_complete::Shell,
        static_: bool,
    },
    ConfigPath,
    ConfigSchema,
    ApiList {
        json: bool,
    },
    ApiCoverage {
        json: bool,
    },
    ApiSchema,
    Instance(&'a cmd::instance::Action),
    IssueHandoff(&'a str),
}

pub(crate) fn classify(command: Option<&Command>) -> CommandIntent<'_> {
    match command {
        None => CommandIntent::Configured,
        Some(command) => classify_command(command),
    }
}

pub(crate) fn classify_with_config<'a>(
    command: Option<&'a Command>,
    cfg: &thegn_core::config::Config,
    profile_name: &str,
) -> CommandIntent<'a> {
    let worktree = cmd::mcp::startup_worktree();
    classify_with_config_for_worktree(command, cfg, profile_name, &worktree)
}

/// Startup classification with an explicit worktree, so tests can exercise the
/// same resolver without changing the process cwd.
pub(crate) fn classify_with_config_for_worktree<'a>(
    command: Option<&'a Command>,
    cfg: &thegn_core::config::Config,
    profile_name: &str,
    worktree: &Path,
) -> CommandIntent<'a> {
    // Startup intent follows the same effective scope resolution used to list
    // and invoke MCP state tools.
    if let Some(Command::Mcp {
        action: cmd::mcp::Action::Serve { scopes, .. },
    }) = command
        && cmd::mcp::serve_scope_is_read_only_for_worktree(
            cfg,
            scopes.as_deref(),
            profile_name,
            worktree,
        )
    {
        return CommandIntent::StateReadOnly;
    }
    classify(command)
}

fn classify_command(command: &Command) -> CommandIntent<'_> {
    use CommandIntent::{Configured, Recovery, SourceInspection, StateReadOnly, Static};
    match command {
        Command::Info(_) => StateReadOnly,
        Command::Env {
            action: cmd::env::Action::Show { .. },
        } => StateReadOnly,
        Command::Wt {
            action: cmd::wt::Action::List(_),
        }
        | Command::List { .. } => StateReadOnly,
        // MCP's effective scope depends on configuration ceilings as well as
        // the flag. Without config, stay conservative; `classify_with_config`
        // handles read-only serve after resolving the effective grant.
        Command::Mcp {
            action: cmd::mcp::Action::Serve { .. },
        } => Configured,
        Command::Instance { action } => Static(StaticIntent::Instance(action)),
        Command::Completions { shell, static_ } => Static(StaticIntent::Completions {
            shell,
            static_: *static_,
        }),
        Command::Config { action } => match action {
            cmd::config::Action::Path => Static(StaticIntent::ConfigPath),
            cmd::config::Action::Schema => Static(StaticIntent::ConfigSchema),
            cmd::config::Action::Show { .. }
            | cmd::config::Action::Get { .. }
            | cmd::config::Action::Validate { .. }
            | cmd::config::Action::Explain { .. } => SourceInspection,
            cmd::config::Action::Edit | cmd::config::Action::Set { .. } => Recovery,
        },
        Command::Creds { .. } => SourceInspection,
        Command::Api { action } => match action {
            cmd::api::Action::List { json } => Static(StaticIntent::ApiList { json: *json }),
            cmd::api::Action::Coverage { json } => {
                Static(StaticIntent::ApiCoverage { json: *json })
            }
            cmd::api::Action::Schema => Static(StaticIntent::ApiSchema),
            cmd::api::Action::Call { .. } => Configured,
        },
        Command::Automations { action } => match action {
            cmd::automations::Action::Test { .. } => SourceInspection,
            cmd::automations::Action::List { .. }
            | cmd::automations::Action::Add { .. }
            | cmd::automations::Action::Rm { .. }
            | cmd::automations::Action::Runs { .. }
            | cmd::automations::Action::Pause { .. }
            | cmd::automations::Action::Resume => Configured,
        },
        // Diagnostic and recovery verbs must keep working when the config
        // or the state store is what is broken: doctor/logs report it,
        // notify hooks and the in-sandbox bridges read no authority config,
        // and `host list`/`host rm` are how a bad stored host row is fixed.
        // They run on the tolerant display projection; nothing publishes it.
        // `debug` is deliberately NOT here: it installs a toolchain and
        // exec-replaces into a binary resolved from `[managed_tools]`, so it
        // is an executing verb and must run on an admitted configuration.
        Command::Doctor { .. }
        | Command::Logs { .. }
        | Command::Notify { .. }
        | Command::Bridge
        | Command::BridgeRevtunnel { .. } => Recovery,
        Command::Host { action } => match action {
            cmd::host::Action::List { .. } | cmd::host::Action::Rm { .. } => Recovery,
            _ => Configured,
        },
        Command::Issue {
            action: cmd::issue::Action::Handoff { issue },
        } => Static(StaticIntent::IssueHandoff(issue)),
        Command::Pr { .. }
        | Command::Lead { .. }
        | Command::Worker { .. }
        | Command::Inbox { .. }
        | Command::Voice { .. }
        | Command::Issue { .. }
        | Command::Kaneo { .. }
        | Command::Dispatch { .. }
        | Command::Stop { .. }
        | Command::Supervise { .. }
        | Command::Autopilot { .. }
        | Command::Builder { .. }
        | Command::Ci { .. }
        | Command::Search(..)
        | Command::Scrub(..)
        | Command::Theme { .. }
        | Command::Share { .. }
        | Command::Forward { .. }
        | Command::Wt { .. }
        | Command::Release { .. }
        | Command::Repo { .. }
        | Command::Open { .. }
        | Command::Diff { .. }
        | Command::Map { .. }
        | Command::Integrate { .. }
        | Command::Land { .. }
        | Command::Merge { .. }
        | Command::Disk { .. }
        | Command::Clean { .. }
        | Command::Repos { .. }
        | Command::Recent { .. }
        | Command::RepoTrust { .. }
        | Command::Secret { .. }
        | Command::Proxy { .. }
        | Command::Env { .. }
        | Command::Zone { .. }
        | Command::Project { .. }
        | Command::Placement { .. }
        | Command::Fleet { .. }
        | Command::Job { .. }
        | Command::Usage(..)
        | Command::Debug { .. }
        | Command::Browser { .. }
        | Command::Mcp { .. }
        | Command::Agent { .. }
        | Command::Skills { .. }
        | Command::Plugin { .. }
        | Command::SandboxArgv { .. }
        | Command::Sandbox { .. }
        | Command::Keys { .. }
        | Command::Db { .. }
        | Command::Setup
        | Command::Serve { .. }
        | Command::Session { .. }
        | Command::Events { .. }
        | Command::Views { .. }
        | Command::Attach { .. }
        | Command::Pair { .. }
        | Command::Daemon { .. }
        | Command::SpriteProxy { .. }
        | Command::VpsSsh { .. }
        | Command::Machine0Ssh { .. }
        | Command::SpriteExec { .. }
        | Command::VercelExec { .. } => Configured,
    }
}

pub(crate) fn dispatch_static(
    intent: StaticIntent<'_>,
    explicit_config: Option<&Path>,
) -> anyhow::Result<()> {
    match intent {
        StaticIntent::Completions { shell, static_ } => {
            crate::complete::print_registration(*shell, static_)
        }
        StaticIntent::ConfigPath => {
            match explicit_config {
                Some(path) => cmd::config::print_path(path),
                None => cmd::config::print_path(&thegn_core::config::Config::path()),
            }
            Ok(())
        }
        StaticIntent::ConfigSchema => {
            cmd::config::print_schema();
            Ok(())
        }
        StaticIntent::ApiList { json } => cmd::api::list(json),
        StaticIntent::ApiCoverage { json } => cmd::api::coverage(json),
        StaticIntent::ApiSchema => cmd::api::print_schema(),
        StaticIntent::Instance(action) => cmd::instance::run_action(action),
        StaticIntent::IssueHandoff(issue) => cmd::issue::print_handoff(issue),
    }
}

#[cfg(test)]
#[path = "command_intent_tests.rs"]
mod tests;
