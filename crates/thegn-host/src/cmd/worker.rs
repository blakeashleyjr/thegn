//! Read-only worker status surfaces.

use anyhow::Result;
use thegn_core::config::Config;
use thegn_core::outln;
use thegn_svc::worker::{WorkerLedger, status::WorkerStatusReport};

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Print the worker ledger as the shared status JSON model.
    Status {
        #[arg(long)]
        json: bool,
    },
}

pub fn run(_cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::Status { json } => {
            let db = thegn_core::db::Db::open_read_only_current()?
                .unwrap_or(thegn_core::db::Db::open_memory()?);
            let ledger = WorkerLedger::new(db);
            let report = crate::agent::block_on_provider(|| async {
                WorkerStatusReport::load(&ledger, None).await
            })?;
            if json {
                crate::cmd::emit_json(&report)?;
            } else {
                outln!("{} worker(s)", report.workers.len());
                for worker in report.workers {
                    outln!("{}  {}  {}", worker.id, worker.state, worker.env);
                }
            }
            Ok(())
        }
    }
}
