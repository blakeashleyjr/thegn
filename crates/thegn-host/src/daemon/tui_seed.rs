//! What the terminal UI hosts the service with when `[daemon] enabled = false`.
//!
//! The in-process host ([`super::in_process`]) is handed everything it needs and
//! opens nothing itself; this is the one place the UI process decides what that
//! is: its own configuration, its own state database, the endpoint the daemon
//! would have used (bound only if a session is opened through the handle, which
//! the TUI does not do while its panes are in-process), and the active profile.
//!
//! Blocking (it opens the database): call it off the UI loop.

use std::sync::Arc;

use anyhow::{Context, Result};
use thegn_core::config::Config;

use super::in_process::InProcessSeed;
use super::service::SharedDb;

/// The seed for the service the TUI hosts in its own process.
///
/// The database is the UI process's ONE long-lived connection, the one its
/// `db_task` writer thread already holds ([`crate::db_task::shared_connection`]),
/// not a second one: a second connection cost three descriptors (db, WAL, shm)
/// and broke the soak's fixed `db fd` ceiling. The service reaches it from
/// `spawn_blocking`, never from the event loop.
pub(crate) fn seed(config: &Config) -> Result<InProcessSeed> {
    let db: SharedDb = crate::db_task::shared_connection()
        .context("open the state database for the in-process service")?;
    Ok(InProcessSeed {
        config: Arc::new(config.clone()),
        db,
        socket: super::socket_path(&config.daemon),
        profile_root: thegn_core::profile::active().root,
    })
}
