//! The network lists recorded per Vercel sandbox, beside the ownership ledger
//! (`vercel-egress.d/<name>.json`), so any later process resumes the sandbox
//! with the same effective policy it was created or admitted with.

use std::path::Path;

use anyhow::{Context, Result};
use thegn_core::fsperm;
use thegn_core::vercel::egress::NetworkLists;

use super::client::checked_name;

/// The subdirectory of the ledger holding the records.
const RECORDS_DIR: &str = "vercel-egress.d";
/// The most one record may hold.
const MAX_RECORD_BYTES: u64 = 1024 * 1024;

fn file_name(name: &str) -> Result<String> {
    Ok(format!("{}.json", checked_name(name)?))
}

/// Record (atomically) the lists sandbox `name` runs with.
pub(super) fn write_at(ledger: &Path, name: &str, lists: &NetworkLists) -> Result<()> {
    let file = file_name(name)?;
    let bytes = serde_json::to_vec(lists)?;
    fsperm::ensure_private_dir(ledger)
        .and_then(|()| fsperm::ensure_private_dir_beneath(ledger, Path::new(RECORDS_DIR)))
        .and_then(|dir| dir.write_owner_only_atomic(&file, &bytes))
        .map(drop)
        .with_context(|| format!("vercel: could not record the network lists of {name}"))
}

/// The recorded lists; `None` only when nothing was recorded. An unreadable
/// record is an error, never absence: treating it as empty could drop a block.
pub(super) fn read_at(ledger: &Path, name: &str) -> Result<Option<NetworkLists>> {
    let file = file_name(name)?;
    let unreadable = || format!("vercel: the recorded network lists of {name} are unreadable");
    let dir = match fsperm::open_private_dir(&ledger.join(RECORDS_DIR)) {
        Ok(dir) => dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(unreadable),
    };
    let Some(bytes) = dir
        .read_regular(&file, MAX_RECORD_BYTES)
        .with_context(unreadable)?
    else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .with_context(unreadable)
}

/// Drop the record of a destroyed sandbox. Idempotent.
pub(super) fn remove_at(ledger: &Path, name: &str) -> Result<()> {
    let file = file_name(name)?;
    match fsperm::open_private_dir(&ledger.join(RECORDS_DIR)) {
        Ok(dir) => dir.remove_file(&file).map(drop).map_err(Into::into),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_corruption_is_not_absence() {
        let ledger = tempfile::tempdir().unwrap();
        let lists = NetworkLists::new(&["example.com".into()], &["evil.example".into()]);
        assert_eq!(read_at(ledger.path(), "tg-a").unwrap(), None);
        write_at(ledger.path(), "tg-a", &lists).unwrap();
        assert_eq!(read_at(ledger.path(), "tg-a").unwrap(), Some(lists));
        assert_eq!(read_at(ledger.path(), "tg-b").unwrap(), None);

        std::fs::write(ledger.path().join(RECORDS_DIR).join("tg-a.json"), b"{").unwrap();
        assert!(read_at(ledger.path(), "tg-a").is_err());

        remove_at(ledger.path(), "tg-a").unwrap();
        remove_at(ledger.path(), "tg-a").unwrap();
        assert_eq!(read_at(ledger.path(), "tg-a").unwrap(), None);
    }
}
