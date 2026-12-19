//! `thegn env disown <name>` removes this controller's Sprites ledger record.
//! It is a ledger-only handover operation and never calls the Sprites API.

use anyhow::{Context, Result};
use thegn_core::outln;

/// Remove the current controller's ledger record for `name`.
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
