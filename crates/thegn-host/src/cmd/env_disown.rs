//! `thegn env disown <name>` relinquishes this controller's Sprites ownership.
//! It is a ledger-only handover operation and never calls the Sprites API.

use anyhow::{Context, Result};
use thegn_core::outln;

/// Relinquish the current controller's ownership of `name`.
pub fn run(name: &str) -> Result<()> {
    thegn_svc::vps::registry::checked_name(name)
        .with_context(|| format!("env disown: {name:?} is not a valid sprite name"))?;
    let owner = thegn_svc::vps::controller::controller_id()
        .context("env disown: cannot read this controller id")?;
    thegn_svc::sprites::ledger::disown(name, &owner)
        .with_context(|| format!("env disown: cannot disown {name}"))?;
    outln!("disowned {name}");
    Ok(())
}
