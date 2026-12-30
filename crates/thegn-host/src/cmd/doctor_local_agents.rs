//! The doctor row that says whether agents can run on this host, and why.

use thegn_core::capabilities::IsolationClass;
use thegn_core::config::{Config, OnMissing, SandboxBackend};
use thegn_core::sandbox::Backend;
use thegn_core::sandbox_floor::{FloorDecision, decide, floor_in_force, miss_policy_in_force};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalAgents {
    /// Agents run inside this backend.
    Sandboxed(Backend),
    /// The configuration allows a bare host launch, and nothing contains it.
    Unsandboxed,
    /// A launch would be admitted, but no agent CLI was found.
    NoAgentCli,
    /// No backend is usable, and these settings rule out the host.
    Refused(String),
}

impl LocalAgents {
    fn state(&self) -> &'static str {
        match self {
            Self::Sandboxed(_) => "sandboxed",
            Self::Unsandboxed => "unsandboxed",
            Self::NoAgentCli => "no-agent-cli",
            Self::Refused(_) => "refused",
        }
    }

    fn can_run(&self) -> bool {
        matches!(self, Self::Sandboxed(_) | Self::Unsandboxed)
    }

    fn reason(&self) -> String {
        match self {
            Self::Sandboxed(backend) => format!("sandboxed by {}", backend.label()),
            Self::Unsandboxed => "UNSANDBOXED: the configuration allows a bare host launch, so \
                 an agent runs as this user with its files and credentials"
                .to_string(),
            Self::NoAgentCli => "no agent CLI was found on PATH".to_string(),
            Self::Refused(settings) => format!(
                "launches are refused: no usable sandbox backend, and the host is ruled out by \
                 {settings}; run agents in a provider environment (`thegn env create`) or \
                 install a sandbox backend"
            ),
        }
    }

    pub(crate) fn line(&self) -> String {
        format!(
            "  local agents  {} \u{2014} {}",
            if self.can_run() { "yes" } else { "no" },
            self.reason()
        )
    }

    pub(crate) fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "state": self.state(),
            "can_run": self.can_run(),
            "reason": self.reason(),
        })
    }
}

/// Judge the configured `[sandbox]` against `selected`, the backend doctor
/// resolved for it ([`Backend::None`] when none is usable).
pub(crate) fn inspect(cfg: &Config, selected: Backend) -> LocalAgents {
    classify(cfg, selected, agent_cli_found(cfg))
}

fn classify(cfg: &Config, selected: Backend, agent_cli: bool) -> LocalAgents {
    if selected == Backend::None {
        let refusals = host_refusals(cfg);
        if !refusals.is_empty() {
            return LocalAgents::Refused(refusals.join(", "));
        }
    }
    if !agent_cli {
        LocalAgents::NoAgentCli
    } else if selected == Backend::None {
        LocalAgents::Unsandboxed
    } else {
        LocalAgents::Sandboxed(selected)
    }
}

/// Every setting that refuses a bare host launch, as the launch path applies
/// them. A session's explicit "run on host" answer is not configuration, so it
/// is not considered.
fn host_refusals(cfg: &Config) -> Vec<String> {
    let sandbox = &cfg.sandbox;
    let mut refusals = Vec::new();
    if sandbox.enabled && sandbox.backend != SandboxBackend::None {
        if sandbox.on_missing == OnMissing::Fail {
            refusals.push("[sandbox] on_missing = \"fail\"".to_string());
        }
        if !thegn_core::launch_backend::auto_chain_names_host(sandbox) {
            refusals.push("a backend selection that does not name the host".to_string());
        }
    }
    if sandbox.enabled && sandbox.profile.hides_home() {
        refusals.push(format!("profile {}", sandbox.profile.as_str()));
    }
    let host = IsolationClass::HostProcess;
    let floor = floor_in_force(sandbox, false);
    if let FloorDecision::Fail(_) = decide(floor, miss_policy_in_force(sandbox), host, host) {
        refusals.push(format!("isolation floor {}", floor.as_str()));
    }
    refusals
}

/// Whether a known agent CLI, or the program of a configured `[[agents]]`
/// entry, can be found.
fn agent_cli_found(cfg: &Config) -> bool {
    let found = |program: &str| {
        thegn_core::util::which_path(program).is_some()
            || (program.contains('/') && std::path::Path::new(program).is_file())
    };
    thegn_core::harness::HARNESSES
        .iter()
        .any(|harness| found(harness.interactive_command()))
        || cfg
            .agents
            .iter()
            .filter_map(|agent| agent.command.split_whitespace().next())
            .any(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::config::{IsolationFloor, SandboxProfile};

    /// A config that lets a launch fall back to the host.
    fn host_allowed() -> Config {
        let mut cfg = Config::default();
        cfg.sandbox.enabled = true;
        cfg.sandbox.backend = SandboxBackend::Auto;
        cfg.sandbox.backend_chain = vec!["host".to_string()];
        cfg.sandbox.profile = SandboxProfile::Hardened;
        cfg.sandbox.isolation_floor = Some(IsolationFloor::Off);
        cfg.sandbox.on_missing = OnMissing::Warn;
        cfg
    }

    #[test]
    fn on_missing_fail_alone_refuses_local_agents() {
        let mut cfg = host_allowed();
        assert_eq!(
            classify(&cfg, Backend::None, true),
            LocalAgents::Unsandboxed
        );
        cfg.sandbox.on_missing = OnMissing::Fail;
        let status = classify(&cfg, Backend::None, true);
        assert_eq!(
            status,
            LocalAgents::Refused("[sandbox] on_missing = \"fail\"".to_string())
        );
        let line = status.line();
        assert!(line.starts_with("  local agents  no "), "{line}");
        assert!(line.contains("no usable sandbox backend"), "{line}");
        let json = status.json();
        assert_eq!(json["state"], "refused");
        assert_eq!(json["can_run"], false);
    }

    #[test]
    fn default_policy_refuses_without_a_backend() {
        let mut cfg = Config::default();
        cfg.sandbox.enabled = true;
        cfg.sandbox.backend = SandboxBackend::Auto;
        let LocalAgents::Refused(why) = classify(&cfg, Backend::None, false) else {
            panic!("the default floor and chain must refuse the host");
        };
        assert!(why.contains("isolation floor"), "{why}");
        assert!(!why.contains("on_missing"), "{why}");
    }

    #[test]
    fn a_ready_backend_and_an_explicit_host_choice_can_run() {
        let mut cfg = host_allowed();
        cfg.sandbox.on_missing = OnMissing::Fail;
        assert_eq!(
            classify(&cfg, Backend::Bwrap, true),
            LocalAgents::Sandboxed(Backend::Bwrap)
        );
        let missing = classify(&cfg, Backend::Bwrap, false);
        assert_eq!(missing, LocalAgents::NoAgentCli);
        assert_eq!(missing.json()["can_run"], false);
        // `on_missing` never applies to a deliberate host choice.
        cfg.sandbox.enabled = false;
        let host = classify(&cfg, Backend::None, true);
        assert_eq!(host, LocalAgents::Unsandboxed);
        assert!(host.line().contains("UNSANDBOXED"));
    }
}
