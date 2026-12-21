//! Explicit setup for the pinned native agent-browser CLI.

use anyhow::Result;
use thegn_core::config::Config;
use thegn_core::msg;

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Install the pinned native CLI without downloading Chrome for Testing.
    Setup,
}

pub fn run(_cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::Setup => {
            let tool = crate::managed_tool::known()
                .into_iter()
                .find(|tool| tool.name == "agent-browser")
                .ok_or_else(|| anyhow::anyhow!("agent-browser managed-tool pin is unavailable"))?;
            crate::managed_tool::install(&tool, false)?;
            msg::info(&format!(
                "agent-browser {} ready — {}",
                tool.version,
                tool.bin_path().display()
            ));
            Ok(())
        }
    }
}
